#![windows_subsystem = "windows"]

mod engine;
mod gfx;
mod notify;
mod passport;
mod tar;

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use gfx::{Canvas, AL_CENTER, AL_LEFT, AL_RIGHT, VA_MID, VA_TOP};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows_sys::Win32::System::Com::*;
use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::LibraryLoader::*;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::System::Threading::{
    AttachThreadInput, CreateMutexW, GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Controls::Dialogs::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const WM_TRAY: u32 = WM_APP + 1;
const WM_DONE: u32 = WM_APP + 2;
const WM_DIRS: u32 = WM_APP + 10;

const ID_NAME_OK: i32 = 201;
const ID_NAME_CANCEL: i32 = 202;

// 逻辑尺寸（DIP，96 DPI 基准），渲染层自己按 DPI 放大
// 972×708 是窗口能被缩到的最小尺寸，也是启动时的默认尺寸：
// 再窄两张连接卡片就挤成一列、再矮下面留白就压没了
const LOG_W: f32 = 972.0;
const LOG_H: f32 = 708.0;
const TITLE_H: f32 = 44.0;
/// 右侧第二行：页面标题 + 功能按钮，独立成一条
const BAR_H: f32 = 64.0;
const SIDE_W: f32 = 180.0;
const FOOT_BAR_H: f32 = 30.0;
const FOOT_Y: f32 = LOG_H - FOOT_BAR_H;

// 浅色主题（0xRRGGBB，直接喂给 Direct2D）
const C_WHITE: u32 = 0xFFFFFF;
const C_SIDE: u32 = 0xF4F4F5;
const C_CONTENT: u32 = 0xFAFAFB;
const C_TEXT: u32 = 0x1B1B1F;
const C_DIM: u32 = 0x6B6B76;
const C_MUTE: u32 = 0x9A9AA2;
const C_LINE: u32 = 0xE7E7EA;
const C_SOFT: u32 = 0xF0F0F2;
const C_HOVER: u32 = 0xF0F0F2;
const C_ACCENT: u32 = 0x2F6BE4;
const C_ACCENT_DOWN: u32 = 0x2557C0;
const C_ACCENT_SOFT: u32 = 0xE9EFFC;
const C_OK: u32 = 0x12A150;
const C_ERR: u32 = 0xD92D20;
const C_WARN: u32 = 0xE08A00;
const C_CLOSE_HOT: u32 = 0xE81123;

// 鼠标悬停目标
const H_NONE: u8 = 0;
const H_CLOSE: u8 = 1;
const H_MIN: u8 = 2;
const H_DEVICE: u8 = 3;
const H_NAV_T: u8 = 4;
const H_NAV_S: u8 = 5;
const H_PRIMARY: u8 = 6;
const H_GHOST: u8 = 7;
const H_CHG0: u8 = 8;
const H_CHG1: u8 = 9;
const H_CHG2: u8 = 10;
const H_QR: u8 = 11;
const H_DISC: u8 = 12;
const H_RESUME: u8 = 13;
const H_NAV_R: u8 = 14;
const H_NAV_C: u8 = 15; // 侧栏：连接设备
const H_CLEARH: u8 = 19;
const H_SW0: u8 = 20; // 20..24 设置→设备互联里的五个开关
const H_SW1: u8 = 21;
const H_SW2: u8 = 22;
const H_SW3: u8 = 23;
const H_SW4: u8 = 24;
const H_SUB0: u8 = 25; // 设置页二级导航，下面几项用不连续的号，避开设备互联里的按钮
const H_SUB1: u8 = 26; // 设备互联
const H_SUB2: u8 = 130; // 账号（27 已被设备互联的通知按钮占了）
const H_SUB3: u8 = 131; // 通知图标
const H_SUB4: u8 = 132; // 诊断
const H_SUB5: u8 = 133; // 关于
const H_NOTI_SET: u8 = 27; // 设备互联里通知那一行的「前往系统设置」
const H_ACCOUNT: u8 = 28; // 设备卡上方的账号卡
const H_LOGIN_BACK: u8 = 29; // 登录页的返回
const H_LOGIN_ACC: u8 = 30; // 登录页：登录账号，自动连接
const H_LOGIN_MAN: u8 = 31; // 登录页：暂不登录，手动连接
const H_AUTO: u8 = 50; // 设置→设备互联：自动连接同账号设备
const H_LOGIN_QR: u8 = 51; // 登录页：失效二维码那一块，点它重新申请
const H_CONN0: u8 = 70; // 同账号设备列表：第 1 行「连接」
const H_CONN1: u8 = 71;
const H_CONN2: u8 = 72;
const H_CONN3: u8 = 73;
const H_ADEV0: u8 = 105; // 同账号设备列表：第 1 行「自动连接」开关（设备级，按 target_id 记）
const H_ADEV1: u8 = 106;
const H_ADEV2: u8 = 107;
const H_ADEV3: u8 = 108;
const H_SCAN: u8 = 74; // 同账号设备：刷新 / 局域网搜索：开始搜索
const H_TAB0: u8 = 80; // 80..82 连接设备页三种方式的切换
const H_TAB1: u8 = 81;
const H_TAB2: u8 = 82;
const H_LQR: u8 = 83; // 连接设备页：获取登录二维码
const H_OPENH0: u8 = 40; // 40..49 接力历史每一行的「打开」，按可视行数算
const H_COPYH0: u8 = 60; // 60..69 接力历史每一行的「复制」
const H_RDIR0: u8 = 90; // 90..94 最近传输每一行的「打开所在文件夹」
const H_ROPEN0: u8 = 100; // 100..104 最近传输每一行的「用默认程序打开」
// 这两个必须避开登录页的 30/31：撞号时 match 先命中登录分支，
// 确认框的 confirm 永远回不到 false，弹窗就卡死关不掉
const H_CFM_OK: u8 = 120; // 清空确认框「清空」
const H_CFM_NO: u8 = 121; // 清空确认框「取消」
const H_CLEARROW: u8 = 122; // 最近传输右上角「清空」
const H_LOGOUT: u8 = 123; // 账号卡菜单里的「退出登录」
const H_LOGOUT_PAGE: u8 = 126; // 连接设备页「登录账号」里显式的「退出登录」
const H_ICON_CLEAR: u8 = 124; // 设置→设备互联：通知图标缓存「清空」
const H_DIAG: u8 = 125; // 设置→设备互联：诊断「检查」
const H_FS0: u8 = 32; // 32..34 设置里三档字号

#[derive(Clone, Copy, Default)]
struct Rect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl Rect {
    fn new(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect { x, y, w, h }
    }
    fn has(&self, px: f32, py: f32) -> bool {
        self.w > 0.0 && px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

#[derive(Clone, Copy, Default)]
struct Hits {
    close: Rect,
    min: Rect,
    device: Rect,
    disc: Rect,
    nav_t: Rect,
    nav_r: Rect,
    /// 侧栏：连接设备
    nav_c: Rect,
    nav_s: Rect,
    primary: Rect,
    ghost: Rect,
    qr: Rect,
    resume: Rect,
    chg: [Rect; 3],
    name_value: Rect,
    /// 设置→设备互联里五个能力各自的开关
    sw: [Rect; 5],
    /// 通知接力那一行的「前往系统设置」
    noti_set: Rect,
    /// 设备卡上方的账号卡
    account: Rect,
    /// 登录页的返回按钮
    login_back: Rect,
    /// 登录页：登录账号，自动连接
    login_acc: Rect,
    /// 登录页：暂不登录，手动连接
    login_man: Rect,
    /// 登录页：已失效的二维码区域（点一下重新申请）
    login_qr: Rect,
    /// 连接设备页：三种方式的分段切换（登录账号 / 扫码连接 / 局域网搜索）
    tabs: [Rect; 3],
    /// 连接设备页：登录账号区块里的「获取登录二维码」
    login_qr_btn: Rect,
    /// 同账号设备列表：每行的「连接」，最多四行
    conn: [Rect; 4],
    /// 同账号设备列表：每行的「自动连接」开关（只对这一台生效）
    conn_auto: [Rect; 4],
    /// 「同账号设备」旁边的刷新
    scan: Rect,
    /// 设置页二级导航（常规 / 设备互联 / 账号 / 通知图标 / 诊断 / 关于）
    sub: [Rect; 6],
    /// 设备互联卡片末尾的「自动连接同账号设备」
    auto_sw: Rect,
    /// 接力历史每行的「打开」按钮（按可视行数来）
    open_hist: [Rect; 10],
    /// 接力历史每行的「复制」按钮（文字类才有）
    copy_hist: [Rect; 10],
    /// 接力历史每一行的整行区域，判断鼠标停在哪一行（用于悬浮显示完整内容）
    hist_row: [Rect; 10],
    /// 这一行的文字在屏幕上有没有被截断
    hist_clip: [bool; 10],
    /// 这一行的「内容」区域：文字行是文字那一格，图片行是缩略图。
    /// 气泡只在这一块里出，时间/类型/来源/按钮上都不算
    hist_body: [Rect; 10],
    /// 接力历史右上角「清空」
    clear_hist: Rect,
    /// 最近传输右上角「清空」（只清列表，不动磁盘文件）
    clear_rows: Rect,
    /// 账号卡弹出来的「退出登录」
    logout: Rect,
    /// 连接设备页「登录账号」里显式的「退出登录」
    logout_page: Rect,
    /// 最近传输每行右侧的两个图标：打开所在文件夹 / 用默认程序打开
    row_dir: [Rect; 5],
    row_open: [Rect; 5],
    /// 清空二次确认框里的两个按钮
    cfm_ok: Rect,
    cfm_no: Rect,
    /// 设置→常规里的三个字号档位
    fs: [Rect; 3],
    /// 设置→设备互联：通知图标缓存的「清空」
    icon_clear: Rect,
    /// 设置→设备互联：诊断卡片右上角的「检查」
    diag: Rect,
}

impl Hits {
    fn id(&self, x: f32, y: f32) -> u8 {
        // 确认框在最上层，先判它
        if self.cfm_no.has(x, y) {
            return H_CFM_NO;
        }
        if self.cfm_ok.has(x, y) {
            return H_CFM_OK;
        }
        if self.close.has(x, y) {
            return H_CLOSE;
        }
        if self.min.has(x, y) {
            return H_MIN;
        }
        if self.nav_c.has(x, y) {
            return H_NAV_C;
        }
        if self.disc.has(x, y) {
            return H_DISC;
        }
        if self.login_acc.has(x, y) {
            return H_LOGIN_ACC;
        }
        if self.login_man.has(x, y) {
            return H_LOGIN_MAN;
        }
        for i in 0..3u8 {
            if self.tabs[i as usize].has(x, y) {
                return H_TAB0 + i;
            }
        }
        if self.login_qr_btn.has(x, y) {
            return H_LQR;
        }
        if self.login_back.has(x, y) {
            return H_LOGIN_BACK;
        }
        if self.account.has(x, y) {
            return H_ACCOUNT;
        }
        if self.logout.has(x, y) {
            return H_LOGOUT;
        }
        if self.logout_page.has(x, y) {
            return H_LOGOUT_PAGE;
        }
        if self.device.has(x, y) {
            return H_DEVICE;
        }
        if self.nav_t.has(x, y) {
            return H_NAV_T;
        }
        if self.nav_r.has(x, y) {
            return H_NAV_R;
        }
        if self.nav_s.has(x, y) {
            return H_NAV_S;
        }
        if self.primary.has(x, y) {
            return H_PRIMARY;
        }
        if self.ghost.has(x, y) {
            return H_GHOST;
        }
        if self.qr.has(x, y) {
            return H_QR;
        }
        if self.resume.has(x, y) {
            return H_RESUME;
        }
        for (i, r) in self.sub.iter().enumerate() {
            if r.has(x, y) {
                return match i {
                    0 => H_SUB0,
                    1 => H_SUB1,
                    2 => H_SUB2,
                    3 => H_SUB3,
                    4 => H_SUB4,
                    _ => H_SUB5,
                };
            }
        }
        if self.auto_sw.has(x, y) {
            return H_AUTO;
        }
        if self.login_qr.has(x, y) {
            return H_LOGIN_QR;
        }
        for (i, r) in self.conn_auto.iter().enumerate() {
            if r.has(x, y) {
                return H_ADEV0 + i as u8;
            }
        }
        for (i, r) in self.conn.iter().enumerate() {
            if r.has(x, y) {
                return H_CONN0 + i as u8;
            }
        }
        if self.scan.has(x, y) {
            return H_SCAN;
        }
        for (i, r) in self.sw.iter().enumerate() {
            if r.has(x, y) {
                return H_SW0 + i as u8;
            }
        }
        if self.noti_set.has(x, y) {
            return H_NOTI_SET;
        }
        if self.icon_clear.has(x, y) {
            return H_ICON_CLEAR;
        }
        if self.diag.has(x, y) {
            return H_DIAG;
        }
        if self.clear_hist.has(x, y) {
            return H_CLEARH;
        }
        if self.clear_rows.has(x, y) {
            return H_CLEARROW;
        }
        for (i, r) in self.row_dir.iter().enumerate() {
            if r.has(x, y) {
                return H_RDIR0 + i as u8;
            }
        }
        for (i, r) in self.row_open.iter().enumerate() {
            if r.has(x, y) {
                return H_ROPEN0 + i as u8;
            }
        }
        for (i, r) in self.open_hist.iter().enumerate() {
            if r.has(x, y) {
                return H_OPENH0 + i as u8;
            }
        }
        for (i, r) in self.copy_hist.iter().enumerate() {
            if r.has(x, y) {
                return H_COPYH0 + i as u8;
            }
        }
        for (i, r) in self.fs.iter().enumerate() {
            if r.has(x, y) {
                return H_FS0 + i as u8;
            }
        }
        for (i, r) in self.chg.iter().enumerate() {
            if r.has(x, y) {
                return H_CHG0 + i as u8;
            }
        }
        H_NONE
    }
}

struct Row {
    name: String,
    size: u64,
    /// 0 发送中 / 1 成功 / 2 失败 / 3 已接收
    status: u8,
    time: String,
    /// 这份文件在磁盘上的位置：用来「打开所在文件夹」和「用默认程序打开」
    path: String,
}

struct App {
    sh: Arc<engine::Shared>,
    hwnd: HWND,
    dpi: u32,
    canvas: Option<Canvas>,
    page: Mutex<u8>,
    /// 连接设备页当前选中的方式：0 登录账号 / 1 扫码连接 / 2 局域网搜索。
    /// 三者互斥——本程序同一时刻只连一台设备，不并列摆三张卡
    login_tab: Mutex<u8>,
    hover: Mutex<u8>,
    /// 改名弹窗
    dlg: Mutex<HWND>,
    /// 正在打开的目录选择窗，避免重复弹好几个
    pick: Mutex<HWND>,
    hit: Mutex<Hits>,
    /// 「来自手机链接」那个通知小窗，同一时间只留一个
    link_toast: Mutex<HWND>,
    /// 上一帧画出来的状态栏文案。只用来判断「状态栏那句话变没变」，
    /// 变了才重画；真正的状态栏内容不在这里，在 engine::Shared.bar
    bar_seen: Mutex<String>,
    rows: Mutex<Vec<Row>>,
    recv_dir: PathBuf,
    /// 接力列表滚上去多少像素（0 表示停在最新一条、顶到最上面）
    hist_scroll: Mutex<f32>,
    /// 列表里第 vi 行现在对应哪条记录（滚动后位置会变，点按钮要按这个找）
    hist_map: Mutex<[usize; 10]>,
    /// 第 vi 行是不是图片行（图片才出气泡，文字行只在被截断时出）
    hist_pic: Mutex<[bool; 10]>,
    /// 设置页二级导航选中项：0 常规 / 1 设备互联
    set_sub: Mutex<u8>,
    last: Mutex<(u8, String, usize, usize, usize, usize)>,
    /// 接力列表里鼠标停住的那一行：(行号(1 起，0 表示没停), 行顶, 行高, 起始毫秒, 已经弹出来了没)
    tt: Mutex<(usize, f32, f32, u64, bool)>,
    /// 「清空接力记录」的二次确认框开着没
    confirm: Mutex<bool>,
    /// 确认框这次清的是哪一样：false 接力记录 / true 最近传输
    confirm_rows: Mutex<bool>,
    /// 已登录时点账号卡弹出来的小菜单（里面就一项「退出登录」）开着没
    acct_menu: Mutex<bool>,
    /// 设置→设备互联里诊断那张卡片的内容：(左标签, 右值, 0 正常 / 1 提醒 / 2 有问题)。
    /// 空表示还没检查过
    diag: Mutex<Vec<(String, String, u8)>>,
    /// 设置页滚到哪了（设备互联那张长页要能滚到底下的诊断）
    set_scroll: Mutex<f32>,
    /// 设置页最多能滚多远，绘制时现算写回，滚轮按它夹住
    set_limit: Mutex<f32>,
    /// 上一次看到的网络状态：只在「断开→连通 / 连通→断开」时给状态栏说一句。
    /// 是否要自动连接、要不要扫，交给 engine::auto_tick 自己判断
    net_seen: Mutex<bool>,
    /// 定时器计数，用来把网络检查压到每 2 秒一次（定时器本身 100 ms 一下）
    net_tick: Mutex<u32>,
}

/// 接力记录被截断时，鼠标停住后浮出来的完整内容。
/// 盖在列表上，宽度跟着列表走，太长的内容封顶 300 高
fn draw_hist_tip(c: &mut Canvas, list_x: f32, list_w: f32, row_y: f32, row_h: f32, bottom: f32, body: &str) {
    let pad = 11.0;
    let bw = (list_w - 24.0).min(452.0);
    let inner = bw - pad * 2.0;
    let th = c.wrap_h(body, 10.5, false, inner).min(300.0);
    let bh = th + pad * 2.0;
    let bx = list_x + 12.0;
    let mut by = row_y + row_h + 6.0;
    if by + bh > bottom - 10.0 {
        // 下面放不开就翻到上面去
        by = (row_y - 6.0 - bh).max(52.0);
    }
    c.round(bx + 1.0, by + 2.0, bw, bh, 8.0, 0xE3E6EA);
    c.round(bx, by, bw, bh, 8.0, C_WHITE);
    c.round_line(bx + 0.5, by + 0.5, bw - 1.0, bh - 1.0, 8.0, C_LINE, 1.0);
    c.text(
        body,
        bx + pad,
        by + pad,
        inner,
        th,
        10.5,
        false,
        C_TEXT,
        AL_LEFT,
        VA_TOP,
        true,
        false,
    );
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

unsafe fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn fmt_size(n: u64) -> String {
    const K: f64 = 1024.0;
    let v = n as f64;
    if v < K {
        format!("{n} B")
    } else if v < K * K {
        format!("{:.1} KB", v / K)
    } else if v < K * K * K {
        format!("{:.1} MB", v / K / K)
    } else {
        format!("{:.2} GB", v / K / K / K)
    }
}

unsafe fn now_stamp() -> String {
    let mut t: SYSTEMTIME = std::mem::zeroed();
    GetLocalTime(&mut t);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

unsafe fn now_hhmmss() -> String {
    let mut t: SYSTEMTIME = std::mem::zeroed();
    GetLocalTime(&mut t);
    format!("{:02}:{:02}:{:02}", t.wHour, t.wMinute, t.wSecond)
}

/// 状态栏只有一句话：写进引擎那个共享变量，界面照着它画。
/// kind 0 普通 / 1 成功 / 2 失败 / 3 进行中
unsafe fn set_bar(app: &App, text: String, kind: u8) {
    engine::say(&app.sh, &text, kind);
}

/// 状态栏提示：走同一个变量
unsafe fn set_tip(app: &App, text: String) {
    set_bar(app, text, 0);
}

unsafe fn client_px(hwnd: HWND) -> (u32, u32) {
    let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    GetClientRect(hwnd, &mut r);
    ((r.right - r.left).max(1) as u32, (r.bottom - r.top).max(1) as u32)
}


// ---------------- 主界面绘制 ----------------

/// 基准字号显示成整数，落到半级时留一位小数
fn fmt_font(v: f32) -> String {
    if (v - v.round()).abs() < 0.05 {
        format!("{}", v.round() as i32)
    } else {
        format!("{:.1}", v)
    }
}

fn status_of(app: &App) -> (u8, String) {
    let g = app.sh.st.lock().unwrap();
    (g.phase, g.msg.clone())
}

fn btn_primary(c: &mut Canvas, r: Rect, label: &str, enabled: bool, hot: bool) {
    let bg = if !enabled {
        C_HOVER
    } else if hot {
        C_ACCENT_DOWN
    } else {
        C_ACCENT
    };
    c.round(r.x, r.y, r.w, r.h, 6.0, bg);
    let fg = if enabled { C_WHITE } else { C_MUTE };
    c.center(label, r.x, r.y, r.w, r.h, 11.5, true, fg);
}

fn btn_ghost(c: &mut Canvas, r: Rect, label: &str, hot: bool, accent: bool) {
    c.round(r.x, r.y, r.w, r.h, 6.0, if hot { C_HOVER } else { C_WHITE });
    c.round_line(r.x + 0.5, r.y + 0.5, r.w - 1.0, r.h - 1.0, 6.0, C_LINE, 1.0);
    let fg = if accent { C_ACCENT } else { C_TEXT };
    c.center(label, r.x, r.y, r.w, r.h, 11.0, false, fg);
}

/// 最近传输行里的「打开所在文件夹」：一个文件夹轮廓
fn icon_folder(c: &mut Canvas, r: Rect, hot: bool) {
    if hot {
        c.round(r.x, r.y, r.w, r.h, 6.0, C_HOVER);
    }
    let fg = if hot { C_TEXT } else { C_MUTE };
    let (cx, cy) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
    // 先把上面那个小标签画出来，不然跟一个空方块分不清
    c.round_line(cx - 7.0, cy - 6.2, 6.0, 3.6, 1.0, fg, 1.3);
    c.round_line(cx - 7.0, cy - 3.9, 14.0, 9.9, 1.6, fg, 1.3);
}

/// 「用默认程序打开」：一个方框 + 一支往右上走的箭头，外链的意思
fn icon_open(c: &mut Canvas, r: Rect, hot: bool) {
    if hot {
        c.round(r.x, r.y, r.w, r.h, 6.0, C_HOVER);
    }
    let fg = if hot { C_TEXT } else { C_MUTE };
    let (cx, cy) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
    c.round_line(cx - 7.0, cy - 2.4, 9.0, 9.0, 1.6, fg, 1.3);
    c.line(cx + 0.4, cy + 0.6, cx + 6.9, cy - 6.0, fg, 1.3);
    c.line(cx + 6.9, cy - 6.0, cx + 2.3, cy - 6.0, fg, 1.3);
    c.line(cx + 6.9, cy - 6.0, cx + 6.9, cy - 1.4, fg, 1.3);
}

/// 开关：一条胶囊 + 一个白点。关掉和没接入的那几项都是灰的
fn sw_pill(c: &mut Canvas, r: Rect, on: bool, enabled: bool) {
    let bg = if !enabled {
        0xE6E6EA
    } else if on {
        C_ACCENT
    } else {
        0xC9C9D1
    };
    c.round(r.x, r.y, r.w, r.h, r.h / 2.0, bg);
    let kr = r.h / 2.0 - 3.0;
    let kx = if on { r.x + r.w - 3.0 - kr } else { r.x + 3.0 + kr };
    c.circle(kx, r.y + r.h / 2.0, kr, C_WHITE);
}

// ---------------- vivo 账号扫码登录 ----------------

struct LoginUi {
    /// 0 空闲 / 1 申请二维码 / 2 待扫码 / 3 已扫待确认 / 4 成功 / 5 失败
    state: u8,
    scan: String,
    nick: String,
    err: String,
}

static LOGIN: Mutex<LoginUi> = Mutex::new(LoginUi {
    state: 0,
    scan: String::new(),
    nick: String::new(),
    err: String::new(),
});

fn logline(s: &str) {
    engine::log(s);
}

fn start_login(sh: Arc<engine::Shared>, hwnd: HWND) {
    {
        let mut g = LOGIN.lock().unwrap();
        if matches!(g.state, 1 | 2 | 3) {
            return;
        }
        g.state = 1;
        g.scan.clear();
        g.nick.clear();
        g.err.clear();
    }
    unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
    // HWND 是指针，不能直接送进线程，转成整数带过去
    let hw = hwnd as isize;

    std::thread::spawn(move || {
        let hwnd = hw as HWND;
        let mut scan = match passport::generate_qr() {
            Ok(s) => s,
            Err(e) => {
                if let Ok(mut g) = LOGIN.lock() {
                    g.state = 5;
                    g.err = e;
                }
                unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
                return;
            }
        };
        if let Ok(mut g) = LOGIN.lock() {
            g.scan = scan.clone();
            g.state = 2;
        }
        unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };

        // 二维码有效期三分钟：2 秒问一次，最多 90 次就收手。绝不常驻轮询。
        let mut ticks = 0u32;
        logline("[login] 二维码已申请");
        loop {
            std::thread::sleep(std::time::Duration::from_millis(2000));
            // 点了返回就把这轮停掉
            if LOGIN.lock().map(|g| g.state).unwrap_or(0) == 0 {
                return;
            }
            ticks += 1;
            if ticks > 90 {
                if let Ok(mut g) = LOGIN.lock() {
                    g.state = 5;
                    g.err = "二维码已过期，点账号卡重试".to_string();
                }
                unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
                return;
            }
            match passport::step(&scan) {
                Ok(passport::Step::Wait) => {}
                Ok(passport::Step::Scanned { nick, .. }) => {
                    if let Ok(mut g) = LOGIN.lock() {
                        if g.state < 3 {
                            g.state = 3;
                            g.nick = nick;
                        }
                    }
                    unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
                }
                Ok(passport::Step::Done(l)) => {
                    let mut avatar_changed = false;
                    if let Ok(mut cfg) = sh.cfg.lock() {
                        cfg.account_token = l.token.clone();
                        cfg.account_open_id = l.openid.clone();
                        cfg.account_name = l.nick.clone();
                        // 只拿地址跟配置里的比，不为这事单独存文件
                        if cfg.account_avatar != l.avatar {
                            avatar_changed = true;
                            cfg.account_avatar = l.avatar.clone();
                        }
                        cfg.save();
                    }
                    if avatar_changed {
                        engine::clear_avatar();
                    }
                    if let Ok(mut g) = LOGIN.lock() {
                        g.state = 4;
                        g.nick = l.nick.clone();
                    }
                    logline(&format!(
                        "[login] 登录成功 openid={} token={}…",
                        l.openid,
                        &l.token[..8.min(l.token.len())]
                    ));
                    // 登录完顺手在局域网里认一遍设备，列表马上有东西可点。
                    // 本次启动若手动断开过、或手机拒绝过，这里只填列表、不自动连（那个标志只在重启时清）
                    engine::scan_lan(Arc::clone(&sh));
                    // 头像单独取一次图，界面下一轮重画就贴上
                    engine::spawn_avatar(Arc::clone(&sh), l.avatar.clone());
                    unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
                    return;
                }
                Ok(passport::Step::Expired) => {
                    // 码失效后不再偷偷换码：留着那张码的位置，盖上遮罩由用户点一下重来
                    if let Ok(mut g) = LOGIN.lock() {
                        g.state = 6;
                        g.err = "二维码已失效".to_string();
                    }
                    logline("[login] 二维码失效，等用户点刷新");
                    unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
                    return;
                }
                Err(e) => {
                    if let Ok(mut g) = LOGIN.lock() {
                        g.state = 5;
                        g.err = e;
                    }
                    unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
                    return;
                }
            }
        }
    });
}

/// 底部状态栏：两个页面共用一份，不然「连接设备」页会漏掉扫描进度和结果。
/// 它只读 engine::Shared.bar 这一个变量，里面有话就画，没话就留白；
/// 整条宽度都归这句话用，不分左右两栏——连接、扫描、复制都是同一句通知，
/// 谁后说谁在上面
fn draw_status_bar(app: &App, c: &mut Canvas, side_w: f32, vw: f32, vh: f32) {
    let foot_y = vh - FOOT_BAR_H;
    let cx = side_w + 20.0;
    let cw = vw - side_w - 40.0;
    c.fill(side_w, foot_y, vw - side_w, 1.0, C_LINE);
    let (text, kind, stamp) = {
        let g = app.sh.bar.lock().unwrap();
        (g.0.clone(), g.1, g.2.clone())
    };
    if text.is_empty() {
        return;
    }
    let col = match kind {
        1 => C_OK,
        2 => C_ERR,
        3 => C_ACCENT,
        _ => C_DIM,
    };
    // 进行中的状态不加时间戳，看着更干净
    let line = if kind == 3 || stamp.is_empty() {
        text
    } else {
        format!("【{stamp}：{text}】")
    };
    c.left(&line, cx, foot_y + 2.0, cw, FOOT_BAR_H - 4.0, 10.5, false, col);
}

/// 账号卡点开后的「退出登录」小菜单：浮在设备卡上面。
/// 单独拿出来是因为连接设备页会在 `draw_login` 之后提前 return，
/// 那一支必须自己再调一次，否则点了卡片状态翻了、界面却没东西
fn draw_acct_menu(app: &App, c: &mut Canvas, hits: &mut Hits, side_w: f32, hover: u8) {
    if !*app.acct_menu.lock().unwrap() {
        return;
    }
    let logged = !app.sh.cfg.lock().map(|g| g.account_token.is_empty()).unwrap_or(true);
    if !logged {
        return;
    }
    let m = Rect::new(12.0, TITLE_H + 10.0 + 52.0 + 4.0, side_w - 24.0, 34.0);
    c.round(m.x, m.y + 3.0, m.w, m.h, 8.0, 0xD6DAE0);
    c.round(m.x, m.y, m.w, m.h, 8.0, C_WHITE);
    c.round_line(m.x + 0.5, m.y + 0.5, m.w - 1.0, m.h - 1.0, 8.0, C_LINE, 1.0);
    if hover == H_LOGOUT {
        c.round(m.x + 4.0, m.y + 4.0, m.w - 8.0, m.h - 8.0, 6.0, 0xFDF0EF);
    }
    c.left("退出登录", m.x + 14.0, m.y, m.w - 20.0, m.h, 11.0, false, C_ERR);
    hits.logout = m;
}

fn draw_login(app: &App, c: &mut Canvas, hits: &mut Hits, side_w: f32, vw: f32, vh: f32) {
    let hover = *app.hover.lock().unwrap();
    // 进这一页先把别处的命中区全清掉，免得点到看不见的按钮
    hits.device = Rect::new(0.0, 0.0, 0.0, 0.0);
    hits.disc = Rect::new(0.0, 0.0, 0.0, 0.0);
    hits.qr = Rect::new(0.0, 0.0, 0.0, 0.0);
    hits.primary = Rect::new(0.0, 0.0, 0.0, 0.0);
    hits.ghost = Rect::new(0.0, 0.0, 0.0, 0.0);
    hits.resume = Rect::new(0.0, 0.0, 0.0, 0.0);
    hits.login_acc = Rect::new(0.0, 0.0, 0.0, 0.0);
    hits.login_man = Rect::new(0.0, 0.0, 0.0, 0.0);
    hits.login_qr = Rect::new(0.0, 0.0, 0.0, 0.0);
    hits.login_qr_btn = Rect::new(0.0, 0.0, 0.0, 0.0);
    // 这一页是侧栏常驻页，上面没有「上一层」，所以不留返回键
    hits.login_back = Rect::new(0.0, 0.0, 0.0, 0.0);
    hits.scan = Rect::new(0.0, 0.0, 0.0, 0.0);
    for i in 0..4 {
        hits.conn[i] = Rect::new(0.0, 0.0, 0.0, 0.0);
    }

    let tab = *app.login_tab.lock().unwrap();
    let (state, scan, nick, err) = {
        let g = LOGIN.lock().unwrap();
        (g.state, g.scan.clone(), g.nick.clone(), g.err.clone())
    };
    let (logged, acct_name) = {
        let g = app.sh.cfg.lock().unwrap();
        (!g.account_token.is_empty(), g.account_name.clone())
    };
    // 握手成功时手机自己会报一次脱敏账号，列表里这台就靠它认
    let phone_acc = app.sh.phone_user.lock().map(|s| s.clone()).unwrap_or_default();
    let (phase, msg, qr) = {
        let g = app.sh.st.lock().unwrap();
        (
            g.phase,
            g.msg.clone(),
            g.qr.as_ref().map(|q| (q.n, q.cells.clone())),
        )
    };

    c.left("连接设备", side_w + 20.0, TITLE_H + 14.0, 240.0, 26.0, 15.0, true, C_TEXT);

    // 三种方式互斥：同一时刻只连一台设备，所以是切换而不是三张并列卡片
    let labels = ["登录账号", "扫码连接", "局域网搜索"];
    let seg_w = 132.0f32;
    let gap = 8.0f32;
    let total = seg_w * 3.0 + gap * 2.0;
    let sx = side_w + (vw - side_w - total) / 2.0;
    let sy = TITLE_H + 52.0;
    for i in 0..3usize {
        let r = Rect::new(sx + i as f32 * (seg_w + gap), sy, seg_w, 34.0);
        hits.tabs[i] = r;
        let on = tab as usize == i;
        let hot = hover == H_TAB0 + i as u8;
        if on {
            c.round(r.x, r.y, r.w, r.h, 8.0, C_ACCENT);
        } else if hot {
            c.round(r.x, r.y, r.w, r.h, 8.0, C_HOVER);
        } else {
            c.round(r.x, r.y, r.w, r.h, 8.0, C_SOFT);
        }
        c.center(
            labels[i],
            r.x,
            r.y,
            r.w,
            r.h,
            11.5,
            on,
            if on { C_WHITE } else { C_TEXT },
        );
    }

    let cx = side_w + 20.0;
    let cw = vw - side_w - 40.0;
    let top = sy + 50.0;
    let body_h = (vh - 30.0 - top).max(240.0);
    let card = Rect::new(cx, top, cw, body_h);
    c.round(card.x, card.y, card.w, card.h, 12.0, C_WHITE);
    c.round_line(card.x + 0.5, card.y + 0.5, card.w - 1.0, card.h - 1.0, 12.0, C_LINE, 1.0);

    // 三个标签共用一套骨架：标题 → 一段说明 → 同一位置的按钮 → 内容区。
    // 按钮一律落在 card.y + 92，切标签时不会上下跳
    let (title, desc) = match tab {
        0 => (
            "登录 vivo 账号",
            "登录后同一账号下的设备直接连，手机不弹确认；断线会自动重连",
        ),
        1 => (
            "手机扫码连接",
            "不登录也能连：手机扫这台电脑上的码，只连本机（办公套件同一时间只连一部设备）",
        ),
        _ => (
            "局域网搜索",
            "通过局域网搜索接入同一网络的同账号设备；不是本账号的手机，需要对方在手机上点一次允许",
        ),
    };
    c.left(title, card.x + 20.0, card.y + 14.0, card.w - 40.0, 22.0, 13.5, true, C_TEXT);
    c.text(
        desc,
        card.x + 20.0,
        card.y + 42.0,
        card.w - 40.0,
        40.0,
        10.0,
        false,
        C_MUTE,
        AL_LEFT,
        VA_TOP,
        true,
        false,
    );

    let btn_y = card.y + 92.0;
    let btn_r = Rect::new(card.x + 20.0, btn_y, 168.0, 36.0);
    let body_y = card.y + 146.0;
    let row_w = card.w - 40.0;

    if tab == 0 {
        if logged {
            // 已登录：同账号设备当场列在这里，不再要求先点一下「查看」
            let scan_busy = app.sh.scan_busy.load(Ordering::Relaxed);
            hits.scan = btn_r;
            btn_ghost(
                c,
                hits.scan,
                if scan_busy { "搜索中…" } else { "刷新设备列表" },
                hover == H_SCAN && !scan_busy,
                false,
            );
            let who = if acct_name.is_empty() {
                "当前账号已登录".to_string()
            } else {
                format!("当前账号：{acct_name}")
            };
            // 「退出登录」摆在明面上：只藏在账号卡点开的菜单里等于没有
            let lo = Rect::new(card.x + card.w - 20.0 - 66.0, btn_y + 5.0, 66.0, 26.0);
            hits.logout_page = lo;
            if hover == H_LOGOUT_PAGE {
                c.round(lo.x, lo.y, lo.w, lo.h, 6.0, 0xFDF0EF);
            }
            c.center("退出登录", lo.x, lo.y, lo.w, lo.h, 10.0, false, C_ERR);
            c.left(
                &who,
                btn_r.x + 184.0,
                btn_y + 9.0,
                (card.w - 224.0 - 74.0).max(60.0),
                18.0,
                10.0,
                false,
                C_MUTE,
            );

            let devs = app.sh.devs.lock().map(|d| d.clone()).unwrap_or_default();
            let cur_ip = app.sh.ip.lock().map(|s| s.clone()).unwrap_or_default();
            if devs.is_empty() {
                // 扫描的进度和结果都走底部状态栏，这里只留一句静态引导
                c.left(
                    "点「刷新设备列表」重新搜索",
                    card.x + 20.0,
                    body_y + 6.0,
                    row_w,
                    18.0,
                    10.5,
                    false,
                    C_MUTE,
                );
            }
            for (i, d) in devs.iter().take(4).enumerate() {
                let row = Rect::new(card.x + 20.0, body_y + i as f32 * 54.0, row_w, 48.0);
                c.round(row.x, row.y, row.w, row.h, 8.0, C_SOFT);
                c.left(&d.name, row.x + 16.0, row.y + 7.0, row.w - 240.0, 16.0, 10.5, true, C_TEXT);
                let sub = if !d.acct.is_empty() {
                    format!("手机号 {} · {}", d.acct, d.ip)
                } else if d.ip == cur_ip && !phone_acc.is_empty() {
                    // 刚重连上时列表还是缓存的旧条目，用手机握手时自报的脱敏号兜底
                    format!("手机号 {phone_acc} · {}", d.ip)
                } else {
                    format!("手机号未识别 · {}", d.ip)
                };
                c.left(&sub, row.x + 16.0, row.y + 25.0, row.w - 240.0, 14.0, 9.0, false, C_MUTE);
                let is_cur = d.ip == cur_ip && !cur_ip.is_empty();
                let (tag, col) = if is_cur {
                    if phase == 2 {
                        ("已连接", C_OK)
                    } else {
                        ("连接中", C_WARN)
                    }
                } else {
                    ("可连接", C_DIM)
                };
                c.text(
                    tag,
                    row.x + row.w - 152.0,
                    row.y + 15.0,
                    64.0,
                    18.0,
                    9.5,
                    false,
                    col,
                    AL_LEFT,
                    VA_MID,
                    false,
                    false,
                );
                // 设备级「自动连接」开关：只关这一台。账号下别的设备（比如平板）
                // 只要它自己没关，仍按设置里那个全局开关走
                let ar = Rect::new(row.x + row.w - 208.0, row.y + 12.0, 56.0, 24.0);
                hits.conn_auto[i] = ar;
                let auto_on = engine::dev_auto_on(&app.sh, &d.tid);
                if hover == H_ADEV0 + i as u8 {
                    c.round(ar.x - 2.0, ar.y - 2.0, ar.w + 4.0, ar.h + 4.0, 13.0, C_ACCENT_SOFT);
                }
                c.round(ar.x, ar.y, ar.w, ar.h, 12.0, if auto_on { 0xEAF3FF } else { C_WHITE });
                c.center(
                    if auto_on { "自动连接" } else { "不自动连" },
                    ar.x,
                    ar.y,
                    ar.w,
                    ar.h,
                    8.5,
                    false,
                    if auto_on { C_ACCENT } else { C_MUTE },
                );
                let br = Rect::new(row.x + row.w - 76.0, row.y + 12.0, 58.0, 24.0);
                hits.conn[i] = br;
                if hover == H_CONN0 + i as u8 {
                    c.round(br.x, br.y, br.w, br.h, 4.0, C_ACCENT_SOFT);
                }
                // 已连接的那台按钮只能是「断开」，摆一个「连接」等于骗人
                let (bt, bc) = if is_cur && phase == 2 {
                    ("断开", C_DIM)
                } else {
                    ("连接", C_ACCENT)
                };
                c.center(bt, br.x, br.y, br.w, br.h, 9.5, true, bc);
            }
        } else if (state == 2 || state == 6) && !scan.is_empty() {
            // 已经有码：码画在内容区，按钮原位换成「重新获取」
            hits.login_qr_btn = btn_r;
            let qs = 196.0f32;
            let oy = body_y;
            if let Ok(code) = qrcode::QrCode::new(scan.as_bytes()) {
                let n = code.width();
                let cell = (qs / n as f32).floor().max(1.0);
                let side = cell * n as f32;
                let ox = card.x + (card.w - side) / 2.0;
                c.fill(ox - 12.0, oy - 12.0, side + 24.0, side + 24.0, C_WHITE);
                let colors = code.to_colors();
                for y in 0..n {
                    for x in 0..n {
                        if colors[y * n + x] == qrcode::Color::Dark {
                            c.fill(ox + x as f32 * cell, oy + y as f32 * cell, cell, cell, C_TEXT);
                        }
                    }
                }
                if state == 6 {
                    // 失效：把码盖掉，写明原因，点码或点按钮都重新申请
                    let mask = Rect::new(ox - 12.0, oy - 12.0, side + 24.0, side + 24.0);
                    hits.login_qr = mask;
                    c.fill(mask.x, mask.y, mask.w, mask.h, C_WHITE);
                    c.center("二维码已失效", mask.x, oy + side / 2.0 - 40.0, mask.w, 22.0, 12.5, true, C_TEXT);
                    c.center("点这里重新申请一张", mask.x, oy + side / 2.0 - 14.0, mask.w, 16.0, 9.5, false, C_MUTE);
                    let br = Rect::new(ox + side / 2.0 - 70.0, oy + side / 2.0 + 12.0, 140.0, 34.0);
                    btn_primary(c, br, "点击刷新", true, hover == H_LOGIN_QR);
                }
                let ty = oy + side + 14.0;
                c.center(
                    "用 vivo 手机「相机」或「设置-账号」扫这个码",
                    card.x,
                    ty,
                    card.w,
                    18.0,
                    10.5,
                    false,
                    C_TEXT,
                );
                c.center("扫完在手机上点「确认登录」", card.x, ty + 22.0, card.w, 16.0, 9.5, false, C_MUTE);
            }
            btn_ghost(c, btn_r, "重新获取", hover == H_LQR, true);
        } else {
            // 没点按钮之前不出码，也不调官方接口
            hits.login_qr_btn = btn_r;
            if state == 1 {
                btn_ghost(c, btn_r, "正在申请…", hover == H_LQR, true);
            } else {
                btn_primary(c, btn_r, "获取登录二维码", true, hover == H_LQR);
            }
            let (txt, col) = match state {
                1 => ("正在向手机申请二维码…".to_string(), C_DIM),
                3 => (
                    format!(
                        "已扫码，请在手机上点「确认登录」{}",
                        if nick.is_empty() {
                            String::new()
                        } else {
                            format!("（{nick}）")
                        }
                    ),
                    C_DIM,
                ),
                4 => ("登录成功".to_string(), C_OK),
                5 => ("登录失败，可以重新获取".to_string(), C_ERR),
                6 => ("二维码已失效".to_string(), C_WARN),
                _ => ("点按钮申请二维码，手机扫码后确认即可".to_string(), C_DIM),
            };
            c.left(
                &txt,
                btn_r.x + 184.0,
                btn_y + 9.0,
                card.w - 224.0,
                18.0,
                10.0,
                false,
                col,
            );
            if state == 5 && !err.is_empty() {
                c.text(
                    &err,
                    card.x + 20.0,
                    body_y,
                    row_w,
                    60.0,
                    9.5,
                    false,
                    C_ERR,
                    AL_LEFT,
                    VA_TOP,
                    true,
                    false,
                );
            } else {
                c.left(
                    "扫码不需要登录，登录只是为了让同账号设备以后能自动连上",
                    card.x + 20.0,
                    body_y,
                    row_w,
                    18.0,
                    9.5,
                    false,
                    C_DIM,
                );
            }
        }
    } else if tab == 1 {
        // 这一栏跟另外两栏不一样：码在上、按钮在码底下。
        // 用户要的是「先看到码，再看到重新获取」，按钮压在上面挡视线
        let qs = 190.0f32;
        let oy = body_y;
        let has_qr = qr.is_some();
        match qr {
            Some((n, cells)) if n > 0 => {
                let cell = qs / n as f32;
                let ox = card.x + (card.w - qs) / 2.0;
                c.fill(ox - 8.0, oy - 8.0, qs + 16.0, qs + 16.0, C_WHITE);
                for y in 0..n {
                    for x in 0..n {
                        if cells[y * n + x] {
                            c.fill(ox + x as f32 * cell, oy + y as f32 * cell, cell + 0.4, cell + 0.4, C_TEXT);
                        }
                    }
                }
                let ty = oy + qs + 14.0;
                c.center("用手机「相机」或「扫一扫」扫码", card.x, ty, card.w, 18.0, 10.5, false, C_TEXT);
                c.center("扫完手机会直接连上这台电脑，不用登录", card.x, ty + 22.0, card.w, 16.0, 9.5, false, C_MUTE);
            }
            _ => {
                // 还没出码：留一块有内容的空态，不是空白也不是假二维码
                let ox = card.x + (card.w - qs) / 2.0;
                c.round(ox, oy, qs, qs, 10.0, C_SOFT);
                let (l1, l2) = if phase == 1 {
                    ("正在向手机申请二维码…", "手机端会弹一次连接请求")
                } else {
                    ("二维码在这里显示", "点下面按钮生成，手机扫码即可")
                };
                c.center(l1, ox, oy + qs / 2.0 - 16.0, qs, 20.0, 11.0, true, C_DIM);
                c.center(l2, ox, oy + qs / 2.0 + 8.0, qs, 18.0, 9.5, false, C_MUTE);
            }
        }
        // 按钮落在码（或空态框）下面，居中
        hits.qr = Rect::new(card.x + (card.w - 168.0) / 2.0, oy + qs + 46.0, 168.0, 36.0);
        if phase == 1 && msg.contains("二维码") {
            btn_ghost(c, hits.qr, "正在申请…", hover == H_QR, true);
        } else {
            btn_primary(
                c,
                hits.qr,
                if has_qr {
                    "重新获取二维码"
                } else {
                    "获取连接二维码"
                },
                true,
                hover == H_QR,
            );
        }
    } else {
        // 局域网搜索：不区分账号，全列出来；昵称 / 手机号 / IP 三个字段都摆
        let all = app.sh.all_devs.lock().map(|d| d.clone()).unwrap_or_default();
        let cur_ip = app.sh.ip.lock().map(|s| s.clone()).unwrap_or_default();
        let scan_busy = app.sh.scan_busy.load(Ordering::Relaxed);
        hits.scan = btn_r;
        btn_primary(
            c,
            hits.scan,
            if scan_busy { "正在搜索…" } else { "搜索局域网设备" },
            !scan_busy,
            hover == H_SCAN && !scan_busy,
        );
        if all.is_empty() {
            c.left(
                "点按钮搜索同一网络里的 vivo 手机",
                card.x + 20.0,
                body_y + 6.0,
                row_w,
                18.0,
                10.5,
                false,
                C_MUTE,
            );
        }
        for (i, d) in all.iter().take(4).enumerate() {
            let row = Rect::new(card.x + 20.0, body_y + i as f32 * 54.0, row_w, 48.0);
            c.round(row.x, row.y, row.w, row.h, 8.0, C_SOFT);
            c.left(&d.name, row.x + 16.0, row.y + 7.0, row.w - 240.0, 16.0, 10.5, true, C_TEXT);
            // 三个字段都摆出来：手机号认人，IP 用来对照路由器/别的软件的列表
            let sub = if !d.acct.is_empty() {
                format!("手机号 {} · {}", d.acct, d.ip)
            } else if d.own && !phone_acc.is_empty() {
                format!("手机号 {phone_acc} · {}", d.ip)
            } else {
                format!("手机号未识别 · {}", d.ip)
            };
            c.left(&sub, row.x + 16.0, row.y + 25.0, row.w - 240.0, 14.0, 9.0, false, C_MUTE);
            let (tag, col) = if d.own {
                ("本账号", C_OK)
            } else {
                ("其他账号", C_DIM)
            };
            c.text(
                tag,
                row.x + row.w - 172.0,
                row.y + 15.0,
                60.0,
                18.0,
                9.5,
                false,
                col,
                AL_LEFT,
                VA_MID,
                false,
                false,
            );
            let br = Rect::new(row.x + row.w - 96.0, row.y + 12.0, 76.0, 24.0);
            hits.conn[i] = br;
            if hover == H_CONN0 + i as u8 {
                c.round(br.x, br.y, br.w, br.h, 4.0, C_ACCENT_SOFT);
            }
            let is_cur = d.ip == cur_ip && !cur_ip.is_empty();
            let (bt, bc) = if is_cur && phase == 2 {
                ("断开", C_DIM)
            } else if is_cur {
                ("连接中", C_WARN)
            } else {
                ("连接", C_ACCENT)
            };
            c.center(bt, br.x, br.y, br.w, br.h, 9.5, true, bc);
        }
        if !all.is_empty() {
            let ty = body_y + all.len().min(4) as f32 * 54.0 + 4.0;
            c.left(
                "「本账号」的设备点连接手机不弹确认；「其他账号」的设备要在对方手机上点一次允许",
                card.x + 20.0,
                ty,
                row_w,
                32.0,
                9.5,
                false,
                C_DIM,
            );
        }
    }
    // 这一页也要有状态栏：扫描的进度和结果都在那儿
    draw_status_bar(app, c, side_w, vw, vh);
}

fn draw_main(app: &App, c: &mut Canvas, hits: &mut Hits) {
    let hover = *app.hover.lock().unwrap();
    let page = *app.page.lock().unwrap();
    let (phase, _msg) = status_of(app);
    let connected = phase == 2;
    // 窗口能拖边改大小：所有布局都按当前客户区现算，不再写死 720×560
    // 注意单位：绘制坐标是 DIP（D2D 目标按 dpi 设过 DPI，1 DIP = dpi/96 像素），
    // 而 GetClientRect 给的是物理像素，所以要除掉缩放才是布局单位
    let (rpw, rph) = unsafe { client_px(app.hwnd) };
    let dpi_k = (app.dpi as f32 / 96.0).max(0.5);
    let vw = (rpw as f32 / dpi_k).max(600.0);
    let vh = (rph as f32 / dpi_k).max(420.0);
    let foot_y = vh - FOOT_BAR_H;
    let font_no = app.sh.cfg.lock().map(|g| g.font).unwrap_or(engine::FONT_DEFAULT);
    let fsc = (font_no / engine::FONT_BASE).max(0.5);
    // 字号调大时侧栏跟着加宽，设备名和 IP 才有地方放
    let side_w = SIDE_W + (fsc - 1.0) * 200.0;

    c.fill(0.0, 0.0, vw, vh, C_WHITE);

    // 左侧栏：从顶上一直到最下，牌子 + 设备卡 + 导航 + 版本号，整条连在一起
    c.fill(0.0, 0.0, side_w, vh, C_SIDE);
    c.fill(side_w - 1.0, 0.0, 1.0, vh, C_LINE);
    c.round(18.0, 13.0, 18.0, 18.0, 5.0, C_ACCENT);
    c.center("V", 18.0, 13.0, 18.0, 18.0, 10.5, true, C_WHITE);
    c.left("Vdrop", 44.0, 0.0, 130.0, TITLE_H, 13.5, true, C_TEXT);

    // 右侧第一行：区域名 + 窗口按钮
    let section = match page {
        1 => "设置",
        2 => "任务接力",
        3 => "连接设备",
        _ => "文件传输",
    };
    c.left(section, side_w + 20.0, 0.0, 260.0, TITLE_H, 12.0, true, C_TEXT);
    c.fill(side_w, TITLE_H - 1.0, vw - side_w, 1.0, C_LINE);

    // 右上角窗口按钮
    hits.min = Rect::new(vw - 92.0, 0.0, 46.0, TITLE_H);
    hits.close = Rect::new(vw - 46.0, 0.0, 46.0, TITLE_H);
    if hover == H_MIN {
        c.fill(hits.min.x, hits.min.y, hits.min.w, hits.min.h, C_HOVER);
    }
    c.fill(hits.min.x + 17.0, hits.min.y + 21.5, 12.0, 1.2, C_TEXT);
    if hover == H_CLOSE {
        c.fill(hits.close.x, hits.close.y, hits.close.w, hits.close.h, C_CLOSE_HOT);
    }
    let xc = hits.close.x + 23.0;
    let yc = hits.close.y + 22.0;
    let col = if hover == H_CLOSE { C_WHITE } else { C_DIM };
    c.line(xc - 5.0, yc - 5.0, xc + 5.0, yc + 5.0, col, 1.3);
    c.line(xc + 5.0, yc - 5.0, xc - 5.0, yc + 5.0, col, 1.3);

    // 账号卡：在设备卡上方。未登录是登录入口，已登录显示昵称
    let ac_y = TITLE_H + 10.0;
    let ac = Rect::new(12.0, ac_y, side_w - 24.0, 52.0);
    hits.account = ac;
    let (ac_nick, ac_logged) = {
        let g = app.sh.cfg.lock().unwrap();
        (g.account_name.clone(), !g.account_token.is_empty())
    };
    c.round(ac.x, ac.y, ac.w, ac.h, 8.0, if hover == H_ACCOUNT { 0xF1F5FF } else { C_WHITE });
    c.round_line(ac.x + 0.5, ac.y + 0.5, ac.w - 1.0, ac.h - 1.0, 8.0, C_LINE, 1.0);
    // 登录后贴真实头像；没登录或图还没取回来，还是那个圆底「V」
    let av = engine::avatar_path();
    let has_av = ac_logged && av.exists();
    if has_av {
        let r = Rect::new(ac.x + 11.0, ac.y + 15.0, 22.0, 22.0);
        c.round(r.x, r.y, r.w, r.h, 5.0, C_SIDE);
        if !c.image(&av.display().to_string(), r.x, r.y, r.w, r.h) {
            c.circle(ac.x + 22.0, ac.y + 26.0, 11.0, C_OK);
            c.center("V", ac.x + 11.0, ac.y + 15.0, 22.0, 22.0, 10.5, true, C_WHITE);
        }
    } else {
        c.circle(ac.x + 22.0, ac.y + 26.0, 11.0, if ac_logged { C_OK } else { C_ACCENT });
        c.center("V", ac.x + 11.0, ac.y + 15.0, 22.0, 22.0, 10.5, true, C_WHITE);
    }
    let (ac_t1, ac_t2) = if ac_logged {
        let t1 = if ac_nick.is_empty() {
            "vivo 账号已登录".to_string()
        } else {
            ac_nick
        };
        (t1, "已登录 · 点这里管理".to_string())
    } else {
        (
            "登录 vivo 账号".to_string(),
            "扫码登录后可自动连接同账号设备".to_string(),
        )
    };
    c.left(&ac_t1, ac.x + 42.0, ac.y + 9.0, ac.w - 52.0, 18.0, 11.0, true, C_TEXT);
    c.left(&ac_t2, ac.x + 42.0, ac.y + 28.0, ac.w - 52.0, 16.0, 9.5, false, C_MUTE);

    // 设备卡：名称按宽度自动换行，卡片高度随行数增长
    let dev = app.sh.phone_name.lock().unwrap().clone();
    let name = if connected && !dev.is_empty() { dev } else { "未连接手机".to_string() };
    let card_x = 12.0;
    let card_w = side_w - 24.0;
    let name_w = card_w - 26.0 - 12.0;
    let name_h = c.wrap_h(&name, 11.5, true, name_w).max(18.0);
    let card = Rect::new(card_x, ac_y + 52.0 + 8.0, card_w, 12.0 + name_h + 4.0 + 15.0 + 12.0);
    hits.device = card;
    c.round(card.x, card.y, card.w, card.h, 8.0, C_WHITE);
    // 没连上时这张卡就是去连接的入口，鼠标上来给个蓝边提示能点
    let hot_entry = !connected && hover == H_DEVICE;
    c.round_line(
        card.x + 0.5,
        card.y + 0.5,
        card.w - 1.0,
        card.h - 1.0,
        8.0,
        if hot_entry { C_ACCENT } else { C_LINE },
        if hot_entry { 1.5 } else { 1.0 },
    );
    let dot = if connected {
        C_OK
    } else if phase == 1 {
        C_WARN
    } else {
        0xC9C9CF
    };
    c.circle(card.x + 16.0, card.y + 21.0, 3.5, dot);
    c.text(
        &name,
        card.x + 26.0,
        card.y + 12.0,
        name_w,
        name_h + 2.0,
        11.5,
        true,
        C_TEXT,
        AL_LEFT,
        VA_TOP,
        true,
        false,
    );
    let ip = app.sh.ip.lock().unwrap().clone();
    let has_qr = app.sh.st.lock().map(|g| g.qr.is_some()).unwrap_or(false);
    let sub = if connected && !ip.is_empty() {
        ip
    } else if has_qr {
        "等待手机扫码".to_string()
    } else if phase == 1 {
        "正在连接…".to_string()
    } else {
        // 左栏这儿没有码可扫，别说「扫码后连接」，就是点一下去连接页
        "点一下去连接".to_string()
    };
    let sub_y = card.y + 12.0 + name_h + 4.0;
    let sub_w = if connected { name_w - 46.0 } else { name_w };
    c.left(&sub, card.x + 26.0, sub_y, sub_w, 15.0, 10.5, false, C_MUTE);

    if connected {
        hits.disc = Rect::new(card.x + card.w - 50.0, sub_y - 2.0, 40.0, 18.0);
        if hover == H_DISC {
            c.round(hits.disc.x, hits.disc.y, hits.disc.w, hits.disc.h, 4.0, C_HOVER);
        }
        c.center("断开", hits.disc.x, hits.disc.y, hits.disc.w, hits.disc.h, 10.0, false, C_DIM);
    }

    // 同账号设备不再挂左栏：点账号卡进「同账号设备」整页列表，
    // 左栏只留账号卡、当前设备卡和导航，避免两处都能发起连接
    let list_h = 0.0f32;

    // 导航

    let nav = |c: &mut Canvas, r: Rect, label: &str, on: bool, hot: bool, kind: u8| {
        if on {
            c.round(r.x, r.y, r.w, r.h, 6.0, C_ACCENT_SOFT);
        } else if hot {
            c.round(r.x, r.y, r.w, r.h, 6.0, C_HOVER);
        }
        let fg = if on { C_ACCENT } else { C_DIM };
        let ix = r.x + 15.0;
        let iy = r.y + r.h / 2.0;
        if kind == 0 {
            // 上下两个箭头，代表双向传输
            c.line(ix, iy - 5.0, ix, iy + 3.0, fg, 1.3);
            c.line(ix, iy - 5.0, ix - 3.0, iy - 1.8, fg, 1.3);
            c.line(ix, iy - 5.0, ix + 3.0, iy - 1.8, fg, 1.3);
            c.line(ix + 10.0, iy + 5.0, ix + 10.0, iy - 3.0, fg, 1.3);
            c.line(ix + 10.0, iy + 5.0, ix + 7.0, iy + 1.8, fg, 1.3);
            c.line(ix + 10.0, iy + 5.0, ix + 13.0, iy + 1.8, fg, 1.3);
        } else if kind == 2 {
            // 接力：左边一个点，一条箭头指向右侧的点
            c.circle(ix - 1.5, iy, 2.1, fg);
            c.line(ix + 2.0, iy, ix + 8.5, iy, fg, 1.3);
            c.line(ix + 8.5, iy, ix + 5.6, iy - 2.4, fg, 1.3);
            c.line(ix + 8.5, iy, ix + 5.6, iy + 2.4, fg, 1.3);
        } else if kind == 3 {
            // 连接设备：一台显示器 + 一条连线
            c.round_line(ix - 1.0, iy - 6.0, 13.0, 9.0, 2.0, fg, 1.3);
            c.line(ix + 1.0, iy + 3.0, ix + 10.0, iy + 6.0, fg, 1.2);
            c.circle(ix + 11.5, iy + 6.5, 1.6, fg);
        } else {
            // 齿轮：外圈 + 八颗齿 + 中间孔
            let bg = if on { C_ACCENT_SOFT } else if hot { C_HOVER } else { C_SIDE };
            let (gx, gy) = (ix + 5.0, iy);
            let dirs = [
                (1.0f32, 0.0f32),
                (0.707, 0.707),
                (0.0, 1.0),
                (-0.707, 0.707),
                (-1.0, 0.0),
                (-0.707, -0.707),
                (0.0, -1.0),
                (0.707, -0.707),
            ];
            for (dx, dy) in dirs {
                c.line(gx + dx * 4.4, gy + dy * 4.4, gx + dx * 6.9, gy + dy * 6.9, fg, 2.2);
            }
            c.circle(gx, gy, 4.8, fg);
            c.circle(gx, gy, 2.2, bg);
        }
        c.left(label, r.x + 38.0, r.y, r.w - 42.0, r.h, 12.5, on, if on { C_ACCENT } else { C_TEXT });
    };
    let nav_y = card.y + card.h + 18.0 + list_h + if list_h > 0.0 { 14.0 } else { 0.0 };
    // 顺序按用得多排：连接设备在最上（第一次用就得先进这里）
    hits.nav_c = Rect::new(8.0, nav_y, side_w - 16.0, 40.0);
    nav(c, hits.nav_c, "连接设备", page == 3, hover == H_NAV_C, 3);
    hits.nav_t = Rect::new(8.0, nav_y + 44.0, side_w - 16.0, 40.0);
    nav(c, hits.nav_t, "文件传输", page == 0, hover == H_NAV_T, 0);
    hits.nav_r = Rect::new(8.0, nav_y + 88.0, side_w - 16.0, 40.0);
    nav(c, hits.nav_r, "任务接力", page == 2, hover == H_NAV_R, 2);

    // 侧栏底部：设置固定在下方（上方一条分割线），再往下是版本条
    let foot_line = vh - FOOT_BAR_H;
    hits.nav_s = Rect::new(8.0, foot_line - 52.0, side_w - 16.0, 40.0);
    c.fill(12.0, hits.nav_s.y - 8.0, side_w - 24.0, 1.0, C_LINE);
    nav(c, hits.nav_s, "设置", page == 1, hover == H_NAV_S, 1);
    c.fill(0.0, foot_line, side_w - 1.0, 1.0, C_LINE);
    c.left(
        &format!("vdrop {}", env!("CARGO_PKG_VERSION")),
        16.0,
        foot_line,
        (side_w - 16.0 - 64.0).max(80.0),
        FOOT_BAR_H,
        10.0,
        false,
        C_MUTE,
    );
    c.text(
        "x64",
        side_w - 60.0,
        foot_line,
        44.0,
        FOOT_BAR_H,
        10.0,
        false,
        C_MUTE,
        AL_RIGHT,
        VA_MID,
        false,
        false,
    );

    // 页面标题栏（右侧第二行：标题 + 功能按钮，单独一条，上下都有分隔线）
    // 设置页不用这一条：上面那行已经写了「设置」，再来一遍就是重复
    // 标题栏高度跟着字号走，字号大了标题和说明才不会叠在一起
    let bar_h = (BAR_H * fsc).max(BAR_H);
    let body_top = if page == 1 { TITLE_H } else { TITLE_H + bar_h };
    if page != 1 {
        c.fill(side_w, TITLE_H, vw - side_w, bar_h, C_WHITE);
        c.fill(side_w, TITLE_H + bar_h - 1.0, vw - side_w, 1.0, C_LINE);
    }

    // 内容区
    c.fill(side_w, body_top, vw - side_w, vh - body_top, C_CONTENT);
    let cx = side_w + 20.0;
    let cw = vw - side_w - 40.0;
    if page != 1 {
        let (title, sub) = match page {
            2 => (
                "任务接力",
                "手机推过来的内容都记在这，最新的在最上面",
            ),
            _ => {
                if connected {
                    ("发送文件", "把文件拖进来，或用右上角「选择文件」发到手机")
                } else {
                    ("连接手机", "手机扫码连接，或直接连上次用过的设备")
                }
            }
        };
        c.left(title, cx, TITLE_H + 6.0, 320.0, 24.0 * fsc, 15.0, true, C_TEXT);
        // 说明文字允许折行：字号调大或者窗口拉窄时也不会被切掉一半；
        // 右侧有按钮的那一行要让开按钮，别被压在下面
        let sub_w = if page == 0 {
            (vw - 20.0 - 96.0 - 8.0 - 108.0 - 12.0 - cx).max(120.0)
        } else {
            (cw - 90.0).max(120.0)
        };
        c.text(
            sub,
            cx,
            TITLE_H + 6.0 + 24.0 * fsc,
            sub_w,
            bar_h - (6.0 + 24.0 * fsc) - 4.0,
            10.0,
            false,
            C_MUTE,
            AL_LEFT,
            VA_TOP,
            true,
            false,
        );
    }

    // 次级按钮：打开接收目录（只有文件传输页才有文件动作）
    if page == 0 {
        hits.ghost = Rect::new(vw - 20.0 - 96.0 - 8.0 - 108.0, TITLE_H + (bar_h - 32.0) / 2.0, 108.0, 32.0);
        btn_ghost(c, hits.ghost, "打开接收目录", hover == H_GHOST, false);
        // 主按钮：选择文件
        hits.primary = Rect::new(vw - 20.0 - 96.0, TITLE_H + (bar_h - 32.0) / 2.0, 96.0, 32.0);
        btn_primary(c, hits.primary, "选择文件", connected, hover == H_PRIMARY);
    } else {
        hits.ghost = Rect::new(0.0, 0.0, 0.0, 0.0);
        hits.primary = Rect::new(0.0, 0.0, 0.0, 0.0);
    }

    if page == 3 {
        // 登录页：盖住正文区，左侧栏和标题栏保留
        c.fill(side_w, TITLE_H, vw - side_w, vh - TITLE_H, C_WHITE);
        c.fill(side_w, TITLE_H - 1.0, vw - side_w, 1.0, C_LINE);
        draw_login(app, c, hits, side_w, vw, vh);
        // 这一支提前 return，账号卡菜单得自己补画一次；
        // 漏了它就会「点了账号卡状态翻了、界面什么也没出现」
        draw_acct_menu(app, c, hits, side_w, hover);
        return;
    }

    let body_y = body_top + 16.0;

    if page == 0 {
        if connected {
            // 卡片高度和两行文字都按字号走，字号调大也能整句放下，不截断
            let drop = Rect::new(cx, body_y, cw, 106.0 * fsc);
            c.round(drop.x, drop.y, drop.w, drop.h, 10.0, C_WHITE);
            c.round_line(drop.x + 0.5, drop.y + 0.5, drop.w - 1.0, drop.h - 1.0, 10.0, C_LINE, 1.0);
            c.center(
                "把文件拖到这里发送",
                drop.x + 20.0,
                drop.y + 26.0 * fsc,
                drop.w - 40.0,
                22.0 * fsc,
                12.5,
                true,
                C_TEXT,
            );
            c.text(
                "也可以点右上角「选择文件」，或在文件上右键选择「发送到手机」",
                drop.x + 20.0,
                drop.y + 48.0 * fsc,
                drop.w - 40.0,
                drop.h - 52.0 * fsc,
                10.5,
                false,
                C_MUTE,
                AL_CENTER,
                VA_TOP,
                true,
                false,
            );

            // 最近传输：至少留三行的高度，行多了再往下长，最多长到状态栏上沿
            // 位置跟着上面的卡片走，卡片因字号变高时不会被压住
            let list_top = drop.y + drop.h + 38.0 * fsc;
            c.left("最近传输", cx, drop.y + drop.h + 16.0 * fsc, 200.0, 16.0, 10.0, false, C_MUTE);
            let shown = app.rows.lock().unwrap().len().clamp(0, 5);
            // 有记录才给「清空」；空列表点它没意义
            if shown > 0 {
                let bw = 56.0 * fsc;
                hits.clear_rows = Rect::new(cx + cw - bw, drop.y + drop.h + 12.0 * fsc, bw, 24.0 * fsc);
                btn_ghost(c, hits.clear_rows, "清空", hover == H_CLEARROW, false);
            }
            let avail_h = (foot_y - 16.0) - list_top;
            let row_h = 42.0 * fsc;
            // 空的时候留三行高给那句提示；有内容就按实际行数长，别撑出一大片白
            let want = if shown == 0 { 3 } else { shown };
            let list_h = (want as f32 * row_h).min(avail_h);
            let list = Rect::new(cx, list_top, cw, list_h);
            c.round(list.x, list.y, list.w, list.h, 10.0, C_WHITE);
            c.round_line(list.x + 0.5, list.y + 0.5, list.w - 1.0, list.h - 1.0, 10.0, C_LINE, 1.0);
            let rows = app.rows.lock().unwrap();
            if rows.is_empty() {
                c.center("还没有传过文件", list.x, list.y + list.h / 2.0 - 10.0, list.w, 20.0, 10.5, false, C_MUTE);
            } else {
                for (i, r) in rows.iter().take(5).enumerate() {
                    let y = list.y + i as f32 * row_h;
                    if i > 0 {
                        c.fill(list.x + 14.0, y, list.w - 28.0, 1.0, C_SOFT);
                    }
                    // 右侧两个图标：文件夹（打开所在文件夹）、外链箭头（默认程序打开）
                    let ic = 24.0 * fsc;
                    let open_r = Rect::new(list.x + list.w - 12.0 - ic, y + (row_h - ic) / 2.0, ic, ic);
                    let dir_r = Rect::new(open_r.x - 6.0 - ic, open_r.y, ic, ic);
                    let (st, col) = match r.status {
                        1 => ("已发送", C_OK),
                        2 => ("失败", C_ERR),
                        3 => ("已接收", C_OK),
                        _ => ("发送中", C_WARN),
                    };
                    // 状态文字让到图标左边，名字再让开状态
                    c.text(
                        st,
                        dir_r.x - 76.0,
                        y + 7.0,
                        68.0,
                        18.0,
                        10.5,
                        false,
                        col,
                        AL_RIGHT,
                        VA_MID,
                        false,
                        false,
                    );
                    let name_w = (dir_r.x - 84.0) - (list.x + 16.0);
                    c.left(&r.name, list.x + 16.0, y + 7.0, name_w, 18.0, 11.5, false, C_TEXT);
                    let meta = if r.size > 0 {
                        format!("{} · {}", fmt_size(r.size), r.time)
                    } else {
                        r.time.clone()
                    };
                    c.left(&meta, list.x + 16.0, y + 24.0, name_w, 16.0, 10.0, false, C_MUTE);
                    // 没有路径就不画图标，点也无从点起
                    if !r.path.is_empty() {
                        icon_folder(c, dir_r, hover == H_RDIR0 + i as u8);
                        icon_open(c, open_r, hover == H_ROPEN0 + i as u8);
                        hits.row_dir[i] = dir_r;
                        hits.row_open[i] = open_r;
                    }
                }
            }
        } else {
            // 未连接页：只剩一个入口，所有连法都在「连接设备」页里，
            // 这里不再重复摆扫码卡和「上次连接」卡
            let area_top = body_y;
            let area_bottom = foot_y - 16.0;
            let card_w = 420.0f32;
            let card_h = 208.0f32;
            let card = Rect::new(
                cx + (cw - card_w) / 2.0,
                area_top + ((area_bottom - area_top - card_h) / 2.0).max(0.0),
                card_w,
                card_h,
            );
            c.round(card.x, card.y, card.w, card.h, 12.0, C_WHITE);
            c.round_line(card.x + 0.5, card.y + 0.5, card.w - 1.0, card.h - 1.0, 12.0, C_LINE, 1.0);
            c.center("未连接手机", card.x, card.y + 34.0, card.w, 22.0, 13.0, true, C_TEXT);
            c.text(
                "登录账号、扫码连接、局域网搜索都在「连接设备」页，选一种就能连",
                card.x + 28.0,
                card.y + 66.0,
                card.w - 56.0,
                36.0,
                10.0,
                false,
                C_MUTE,
                AL_CENTER,
                VA_TOP,
                true,
                false,
            );
            hits.resume = Rect::new(card.x + (card.w - 168.0) / 2.0, card.y + 132.0, 168.0, 38.0);
            btn_primary(c, hits.resume, "去连接设备", true, hover == H_RESUME);
        }
    } else if page == 1 {
        // 设置页：标题栏已经写了「设置」，下面直接从侧栏边起分成左右两栏——
        // 左栏是二级导航（常规 / 设备互联），右栏是这一页的标题、介绍和具体配置
        let sub = *app.set_sub.lock().unwrap();
        let col_x = side_w + 150.0;
        let col_top = body_top;
        // 左栏刷白，跟右栏的内容底色区分开，中缝一条竖线
        c.fill(side_w, col_top, col_x - side_w, foot_y - col_top, C_WHITE);
        c.fill(col_x, col_top, 1.0, foot_y - col_top, C_LINE);

        let subs = ["常规", "设备互联", "账号", "通知图标", "诊断", "关于"];
        for (i, label) in subs.iter().enumerate() {
            let r = Rect::new(side_w + 10.0, col_top + 14.0 + i as f32 * 40.0, col_x - side_w - 20.0, 34.0);
            hits.sub[i] = r;
            let sel = sub == i as u8;
            let hot = hover == match i {
                0 => H_SUB0,
                1 => H_SUB1,
                2 => H_SUB2,
                3 => H_SUB3,
                4 => H_SUB4,
                _ => H_SUB5,
            };
            if sel {
                c.round(r.x, r.y, r.w, r.h, 8.0, C_SOFT);
            } else if hot {
                c.round(r.x, r.y, r.w, r.h, 8.0, C_CONTENT);
            }
            c.left(
                label,
                r.x + 12.0,
                r.y,
                r.w - 16.0,
                r.h,
                11.5,
                sel,
                if sel { C_TEXT } else { C_DIM },
            );
        }

        let px = col_x + 18.0;
        let pw = vw - px - 20.0;

        if sub == 0 {
            // 常规：电脑名、两个目录，改动都落 config.json
            c.left("常规", px, col_top + 10.0, pw, 20.0, 12.5, true, C_TEXT);
            c.left("电脑名字、电脑接收目录、手机保存目录", px, col_top + 32.0, pw, 16.0, 10.0, false, C_MUTE);

            let myname = app.sh.cfg.lock().unwrap().name.clone();
            let recv = app.recv_dir.display().to_string();
            let pdir = app.sh.phone_dir.lock().unwrap().clone();
            let labels = ["电脑名称", "电脑接收目录", "手机保存目录"];
            let values = [myname, recv, pdir];
            // 先按实际换行行数把三行的高度量出来，路径长就多占两行，不省略
            let val_w = (pw - 92.0).max(120.0);
            let mut hs = [0f32; 3];
            let mut ys = [0f32; 3];
            let mut used = 0.0f32;
            for i in 0..3 {
                hs[i] = c.wrap_h(&values[i], 11.5, false, val_w).max(17.0);
                ys[i] = used;
                used += (12.0 + 16.0 + hs[i] + 12.0).max(72.0);
            }
            // 第四行（界面字号）：控件 + 一行说明
            let fs_h = 32.0 + 26.0 * fsc + 6.0 + 18.0 + 8.0;

            let card = Rect::new(px, col_top + 56.0, pw, used + fs_h);
            c.round(card.x, card.y, card.w, card.h, 10.0, C_WHITE);
            c.round_line(card.x + 0.5, card.y + 0.5, card.w - 1.0, card.h - 1.0, 10.0, C_LINE, 1.0);

            for i in 0..3 {
                let y = card.y + ys[i];
                if i > 0 {
                    c.fill(card.x + 14.0, y, card.w - 28.0, 1.0, C_SOFT);
                }
                c.left(labels[i], card.x + 14.0, y + 12.0, card.w - 90.0, 16.0, 10.0, false, C_MUTE);
                c.text(
                    &values[i],
                    card.x + 14.0,
                    y + 30.0,
                    val_w,
                    hs[i] + 2.0,
                    11.5,
                    false,
                    C_TEXT,
                    AL_LEFT,
                    VA_TOP,
                    true,
                    false,
                );
                hits.chg[i] = Rect::new(card.x + card.w - 70.0, y + 24.0, 58.0, 26.0);
                let hot = hover == H_CHG0 + i as u8;
                btn_ghost(c, hits.chg[i], "更改", hot, false);
            }
            hits.name_value = Rect::new(card.x + 14.0, card.y + ys[0] + 30.0, val_w, hs[0] + 2.0);

            // 第四行：界面字号。给一个基准字号，界面上其他文字都按它等比缩放
            {
                let y = card.y + used;
                c.fill(card.x + 14.0, y, card.w - 28.0, 1.0, C_SOFT);
                c.left("界面字号", card.x + 14.0, y + 12.0, card.w - 90.0, 16.0, 10.0, false, C_MUTE);
                let cur = app.sh.cfg.lock().map(|g| g.font).unwrap_or(engine::FONT_DEFAULT);
                let bx = card.x + 14.0;
                let by = y + 32.0;
                let bh = 26.0 * fsc;
                let (w1, w2) = (30.0 * fsc, 66.0 * fsc);
                hits.fs[0] = Rect::new(bx, by, w1, bh);
                hits.fs[1] = Rect::new(bx + w1, by, w2, bh);
                hits.fs[2] = Rect::new(bx + w1 + w2, by, w1, bh);
                // 一条整体的加减器，分段之间用细线隔开
                c.round(bx, by, w1 * 2.0 + w2, bh, 8.0, C_WHITE);
                c.round_line(bx + 0.5, by + 0.5, w1 * 2.0 + w2 - 1.0, bh - 1.0, 8.0, C_LINE, 1.0);
                c.fill(bx + w1, by + 4.0, 1.0, bh - 8.0, C_SOFT);
                c.fill(bx + w1 + w2, by + 4.0, 1.0, bh - 8.0, C_SOFT);
                for i in 0..3 {
                    let r = hits.fs[i];
                    if hover == H_FS0 + i as u8 {
                        c.round(r.x + 1.0, r.y + 1.0, r.w - 2.0, r.h - 2.0, 7.0, C_SOFT);
                    }
                }
                c.center("−", hits.fs[0].x, by, w1, bh, 14.0, false, C_TEXT);
                c.center(
                    &fmt_font(cur),
                    hits.fs[1].x,
                    by,
                    w2,
                    bh,
                    11.5,
                    true,
                    C_TEXT,
                );
                c.center("+", hits.fs[2].x, by, w1, bh, 14.0, false, C_TEXT);
                c.left(
                    "每点一次一级，点中间的数字回到 14 号",
                    bx,
                    by + bh + 6.0,
                    card.w - 28.0,
                    16.0,
                    9.5,
                    false,
                    C_MUTE,
                );
            }

            c.text(
                "改动会写入程序目录下的 config.json；电脑名在下次连接时生效。",
                px,
                card.y + card.h + 14.0,
                pw,
                34.0,
                10.0,
                false,
                C_MUTE,
                AL_LEFT,
                VA_TOP,
                true,
                false,
            );
        } else if sub == 1 {
            // 设备互联：官方那五项接力能力，开哪项手机才推哪项。文案照官方客户端写。
            // 这一页内容比窗口高，整段跟着滚轮走；上下裁到内容区，别画到工具栏和状态栏上
            let col_top0 = col_top;
            let off = *app.set_scroll.lock().unwrap();
            c.clip(
                col_x - 6.0,
                col_top0 - 6.0,
                vw - col_x + 12.0,
                (foot_y + 6.0) - (col_top0 - 6.0),
            );
            let col_top = col_top0 - off;
            c.left("设备互联", px, col_top + 10.0, pw, 20.0, 12.5, true, C_TEXT);
            c.left("只影响这台电脑，拨动开关立刻同步给手机", px, col_top + 32.0, pw, 16.0, 10.0, false, C_MUTE);

            let items: [(&str, &str, &str, &str, bool); 5] = [
                (
                    "贴",
                    "剪贴板接力",
                    "在手机或电脑上复制图片（含GIF）和文字，可粘贴到已连接的设备（一次仅能粘贴9张图片）。",
                    "",
                    false,
                ),
                ("码", "验证码接力", "允许在电脑端查看、复制手机接收的短信验证码。", "", false),
                (
                    "铃",
                    "通知接力",
                    "允许在电脑端实时接收和处理手机的通知（手机投屏、电脑模式、屏幕扩展时不接力）。",
                    "为了您能看到通知，请在系统设置中允许 vivo 办公套件通知。",
                    true,
                ),
                ("链", "浏览器链接接力", "允许在电脑端打开手机的链接。", "", false),
                ("图", "图片接力", "允许在电脑端查看、复制和保存手机截屏、拍摄的图片。", "", false),
            ];
            let conn = app.sh.st.lock().map(|g| g.phase == 2).unwrap_or(false);
            let ons = [
                app.sh.on_clip.load(std::sync::atomic::Ordering::Relaxed),
                app.sh.on_code.load(std::sync::atomic::Ordering::Relaxed),
                app.sh.on_notify.load(std::sync::atomic::Ordering::Relaxed),
                app.sh.on_brower.load(std::sync::atomic::Ordering::Relaxed),
                app.sh.on_pic.load(std::sync::atomic::Ordering::Relaxed),
            ];
            let tx = px + 12.0 + 26.0 + 10.0;
            let tw = pw - 12.0 - 26.0 - 10.0 - 12.0 - 46.0;
            // 行高按介绍文字折几行现算，官方那些话长短差得多
            let mut hs = [0f32; 5];
            for i in 0..5 {
                let mut h = 12.0 + 18.0 + 3.0;
                h += c.wrap_h(items[i].2, 9.5, false, tw).max(13.0);
                if !items[i].3.is_empty() {
                    h += c.wrap_h(items[i].3, 9.5, false, tw).max(13.0);
                }
                if items[i].4 {
                    h += 17.0;
                }
                hs[i] = h + 12.0;
            }
            let total_h: f32 = hs.iter().sum();
            let card = Rect::new(px, col_top + 56.0, pw, total_h);
            c.round(card.x, card.y, card.w, card.h, 10.0, C_WHITE);
            c.round_line(card.x + 0.5, card.y + 0.5, card.w - 1.0, card.h - 1.0, 10.0, C_LINE, 1.0);
            let mut y = card.y;
            for (i, (glyph, name, desc, desc2, link)) in items.iter().enumerate() {
                if i > 0 {
                    c.fill(card.x + 14.0, y, card.w - 28.0, 1.0, C_SOFT);
                }
                let badge = Rect::new(card.x + 12.0, y + 12.0, 26.0, 26.0);
                c.round(badge.x, badge.y, badge.w, badge.h, 8.0, C_SOFT);
                c.center(glyph, badge.x, badge.y, badge.w, badge.h, 12.0, true, C_MUTE);
                c.left(name, tx, y + 10.0, tw, 18.0, 12.0, true, C_TEXT);
                let mut dy = y + 31.0;
                let dh = c.wrap_h(desc, 9.5, false, tw).max(13.0);
                c.text(
                    desc,
                    tx,
                    dy,
                    tw,
                    dh,
                    9.5,
                    false,
                    C_MUTE,
                    AL_LEFT,
                    VA_TOP,
                    true,
                    false,
                );
                dy += dh;
                if !desc2.is_empty() {
                    let d2 = c.wrap_h(desc2, 9.5, false, tw).max(13.0);
                    c.text(
                        desc2,
                        tx,
                        dy,
                        tw,
                        d2,
                        9.5,
                        false,
                        C_MUTE,
                        AL_LEFT,
                        VA_TOP,
                        true,
                        false,
                    );
                    dy += d2;
                }
                if *link {
                    // 官方原话下面那条蓝字，点了直接开 Windows 的通知设置
                    // 不省略：这行就六个字，宁可框宽一点也不能出现「…」
                    let lr = Rect::new(tx, dy, 78.0 * fsc, 17.0 * fsc);
                    hits.noti_set = lr;
                    c.text(
                        "前往系统设置",
                        lr.x,
                        lr.y,
                        lr.w,
                        lr.h,
                        9.5,
                        false,
                        if hover == H_NOTI_SET { C_ACCENT_DOWN } else { C_ACCENT },
                        AL_LEFT,
                        VA_MID,
                        false,
                        false,
                    );
                }
                let r = Rect::new(card.x + card.w - 12.0 - 40.0, y + 14.0, 40.0, 22.0);
                hits.sw[i] = r;
                sw_pill(c, r, ons[i], conn);
                y += hs[i];
            }

            // 这一页有多长交给滚轮：底边含滚动偏移，减回去才是全文高度
            let total = card.y + card.h + off - col_top0 + 14.0;
            let view = foot_y - col_top0 + 6.0;
            *app.set_limit.lock().unwrap() = (total - view).max(0.0);
            c.unclip();
        } else if sub == 2 {
            // 账号：登录之后同一 WLAN 下能直接连上你账号里的设备
            c.left("账号", px, col_top + 10.0, pw, 20.0, 12.5, true, C_TEXT);
            c.left(
                "登录 vivo 账号后，同一 WLAN 下的设备能直接连上，不用每次扫码",
                px,
                col_top + 32.0,
                pw,
                16.0,
                10.0,
                false,
                C_MUTE,
            );
            let tx = px + 12.0 + 26.0 + 10.0;
            let tw = pw - 12.0 - 26.0 - 10.0 - 12.0 - 46.0;
            let acard = Rect::new(px, col_top + 56.0, pw, 74.0);
            c.round(acard.x, acard.y, acard.w, acard.h, 10.0, C_WHITE);
            c.round_line(
                acard.x + 0.5,
                acard.y + 0.5,
                acard.w - 1.0,
                acard.h - 1.0,
                10.0,
                C_LINE,
                1.0,
            );
            let (acct_on, acct_logged) = {
                let g = app.sh.cfg.lock().unwrap();
                (g.auto_connect, !g.account_token.is_empty())
            };
            let badge = Rect::new(acard.x + 12.0, acard.y + 12.0, 26.0, 26.0);
            c.round(badge.x, badge.y, badge.w, badge.h, 8.0, C_SOFT);
            c.center("号", badge.x, badge.y, badge.w, badge.h, 12.0, true, C_MUTE);
            c.left("自动连接同账号设备", tx, acard.y + 10.0, tw, 18.0, 12.0, true, C_TEXT);
            c.text(
                if acct_logged {
                    "启动时若同一 WLAN 下有你账号里的设备，直接连上去，不用再扫码"
                } else {
                    "需要先登录 vivo 账号；没登录时这项不起作用"
                },
                tx,
                acard.y + 31.0,
                tw,
                26.0,
                9.5,
                false,
                C_MUTE,
                AL_LEFT,
                VA_TOP,
                true,
                false,
            );
            let r = Rect::new(acard.x + acard.w - 12.0 - 40.0, acard.y + 14.0, 40.0, 22.0);
            hits.auto_sw = r;
            sw_pill(c, r, acct_on, acct_logged);
        } else if sub == 3 {
            // 通知图标：手机上那条通知左边是什么图，电脑就显示什么图。图是现从手机取的、
            // 存在程序目录里，这里告诉用户存了多少张、能一键清掉
            c.left("通知图标", px, col_top + 10.0, pw, 20.0, 12.5, true, C_TEXT);
            c.left(
                "手机那条通知左边是什么图，电脑上就显示什么图",
                px,
                col_top + 32.0,
                pw,
                16.0,
                10.0,
                false,
                C_MUTE,
            );
            let tx = px + 12.0 + 26.0 + 10.0;
            let tw = pw - 12.0 - 26.0 - 10.0 - 12.0 - 46.0;
            let icard = Rect::new(px, col_top + 56.0, pw, 74.0);
            c.round(icard.x, icard.y, icard.w, icard.h, 10.0, C_WHITE);
            c.round_line(
                icard.x + 0.5,
                icard.y + 0.5,
                icard.w - 1.0,
                icard.h - 1.0,
                10.0,
                C_LINE,
                1.0,
            );
            let ib = Rect::new(icard.x + 12.0, icard.y + 12.0, 26.0, 26.0);
            c.round(ib.x, ib.y, ib.w, ib.h, 8.0, C_SOFT);
            c.center("图", ib.x, ib.y, ib.w, ib.h, 12.0, true, C_MUTE);
            c.left("通知图标缓存", tx, icard.y + 10.0, tw, 18.0, 12.0, true, C_TEXT);
            let (ic_n, ic_bytes) = engine::icon_cache_stat();
            let ic_desc = if ic_n == 0 {
                "还没有图。收到通知时按手机上那张图取一张存下来，存在程序目录「图标缓存」里"
                    .to_string()
            } else {
                format!("共 {ic_n} 个图标 · {}", fmt_size(ic_bytes))
            };
            c.text(
                &ic_desc,
                tx,
                icard.y + 31.0,
                tw,
                26.0,
                9.5,
                false,
                C_MUTE,
                AL_LEFT,
                VA_TOP,
                true,
                false,
            );
            // 一张都没有时按钮不出现，没东西可清
            if ic_n > 0 {
                hits.icon_clear =
                    Rect::new(icard.x + icard.w - 12.0 - 56.0, icard.y + 14.0, 56.0, 22.0);
                btn_ghost(c, hits.icon_clear, "清空", hover == H_ICON_CLEAR, false);
            }
        } else if sub == 4 {
            // 诊断：官方客户端跑过之后端口可能还被它占着，这里现查一遍，出问题好定位
            c.left("诊断", px, col_top + 10.0, pw, 20.0, 12.5, true, C_TEXT);
            c.left(
                "本机端口、官方客户端、到手机的通道，接力不稳时先看这里",
                px,
                col_top + 32.0,
                pw,
                16.0,
                10.0,
                false,
                C_MUTE,
            );
            let lines = app.diag.lock().map(|g| g.clone()).unwrap_or_default();
            // 值可能长（网卡硬件名就是一长串），先量出每行多高，卡片高度按实际算
            let vw = pw - 128.0 - 12.0;
            let mut rh: Vec<f32> = Vec::new();
            for (_, val, lv) in lines.iter() {
                rh.push(c.wrap_h(val, 10.5, *lv != 0, vw).max(20.0) + 6.0);
            }
            let body_h: f32 = if lines.is_empty() {
                24.0
            } else {
                rh.iter().sum()
            };
            let dcard = Rect::new(px, col_top + 56.0, pw, 16.0 + body_h + 10.0);
            c.round(dcard.x, dcard.y, dcard.w, dcard.h, 10.0, C_WHITE);
            c.round_line(
                dcard.x + 0.5,
                dcard.y + 0.5,
                dcard.w - 1.0,
                dcard.h - 1.0,
                10.0,
                C_LINE,
                1.0,
            );
            let db = Rect::new(dcard.x + dcard.w - 12.0 - 56.0, dcard.y + 12.0, 56.0, 22.0);
            hits.diag = db;
            btn_ghost(c, db, "检查", hover == H_DIAG, false);
            if lines.is_empty() {
                c.text(
                    "点右上「检查」，看本机 8903/8904 被谁占着、官方客户端在不在跑、到手机的通道通不通",
                    dcard.x + 14.0,
                    dcard.y + 13.0,
                    dcard.w - 24.0 - 64.0,
                    24.0,
                    10.5,
                    false,
                    C_MUTE,
                    AL_LEFT,
                    VA_TOP,
                    true,
                    false,
                );
            } else {
                let mut ly = dcard.y + 14.0;
                for (i, (k, val, lv)) in lines.iter().enumerate() {
                    let hh = rh[i] - 6.0;
                    c.left(k, dcard.x + 14.0, ly, 108.0, hh, 10.5, false, C_MUTE);
                    let col = match lv {
                        0 => C_DIM,
                        1 => C_WARN,
                        _ => C_ERR,
                    };
                    c.text(
                        val,
                        dcard.x + 128.0,
                        ly,
                        vw,
                        hh,
                        10.5,
                        *lv != 0,
                        col,
                        AL_LEFT,
                        VA_TOP,
                        true,
                        false,
                    );
                    ly += rh[i];
                }
            }
            c.text(
                "「手机 10191」那一项会向手机发一次连接试探，不影响正在用的接力。",
                px,
                dcard.y + dcard.h + 12.0,
                pw,
                32.0,
                9.5,
                false,
                C_MUTE,
                AL_LEFT,
                VA_TOP,
                true,
                false,
            );
        } else {
            // 关于：这个程序是什么、用什么写的
            c.left("关于", px, col_top + 10.0, pw, 20.0, 12.5, true, C_TEXT);
            c.left(
                "这个程序是什么、用什么写的",
                px,
                col_top + 32.0,
                pw,
                16.0,
                10.0,
                false,
                C_MUTE,
            );

            let acard = Rect::new(px, col_top + 56.0, pw, 86.0);
            c.round(acard.x, acard.y, acard.w, acard.h, 10.0, C_WHITE);
            c.round_line(
                acard.x + 0.5,
                acard.y + 0.5,
                acard.w - 1.0,
                acard.h - 1.0,
                10.0,
                C_LINE,
                1.0,
            );
            let badge = Rect::new(acard.x + 14.0, acard.y + 14.0, 34.0, 34.0);
            c.round(badge.x, badge.y, badge.w, badge.h, 9.0, C_ACCENT_SOFT);
            c.center("V", badge.x, badge.y, badge.w, badge.h, 16.0, true, C_ACCENT);
            c.left("vdrop", acard.x + 60.0, acard.y + 13.0, 240.0, 22.0, 14.0, true, C_TEXT);
            c.text(
                env!("CARGO_PKG_VERSION"),
                acard.x,
                acard.y + 16.0,
                acard.w - 14.0,
                20.0,
                10.0,
                false,
                C_MUTE,
                AL_RIGHT,
                VA_TOP,
                false,
                false,
            );
            c.text(
                "vivo 办公套件的极简复刻：手机的通知、复制的文字、传过来的文件，在电脑上直接处理，一个 exe 就够。",
                acard.x + 60.0,
                acard.y + 40.0,
                acard.w - 60.0 - 14.0,
                40.0,
                10.0,
                false,
                C_MUTE,
                AL_LEFT,
                VA_TOP,
                true,
                false,
            );

            let ky = acard.y + acard.h + 36.0;
            c.left("用到的库", px, ky - 24.0, pw, 18.0, 12.5, true, C_TEXT);
            let libs: [(&str, &str); 6] = [
                ("windows / windows-sys", "直接调 Win32：窗口、托盘、局域网、系统通知"),
                ("Direct2D · DirectWrite", "界面全部自绘，没有用任何 UI 框架"),
                ("rustls", "TLS，接受手机的自签证书"),
                ("serde_json", "和手机之间的帧都是 JSON"),
                ("rsa · aes · cbc · md-5 · base64", "登录、握手和令牌解码"),
                ("qrcode", "扫码登录的二维码"),
            ];
            let kcard = Rect::new(px, ky, pw, 16.0 + libs.len() as f32 * 26.0 + 10.0);
            c.round(kcard.x, kcard.y, kcard.w, kcard.h, 10.0, C_WHITE);
            c.round_line(
                kcard.x + 0.5,
                kcard.y + 0.5,
                kcard.w - 1.0,
                kcard.h - 1.0,
                10.0,
                C_LINE,
                1.0,
            );
            let mut ly = kcard.y + 12.0;
            for (name, use_it) in libs {
                c.left(name, kcard.x + 14.0, ly, 210.0, 22.0, 10.0, true, C_TEXT);
                c.text(
                    use_it,
                    kcard.x + 230.0,
                    ly,
                    kcard.w - 244.0,
                    22.0,
                    10.0,
                    false,
                    C_MUTE,
                    AL_LEFT,
                    VA_TOP,
                    true,
                    false,
                );
                ly += 26.0;
            }
        }
    } else {
        // 任务接力页：只放接力记录，能力开关在「设置 → 设备互联」里
        let hist = app.sh.hist.lock().map(|h| h.clone()).unwrap_or_default();
        let hy = body_y - 4.0;
        let total = hist.len();
        let title = if total > 1 {
            format!("最近接力 · 共 {total} 条")
        } else {
            "最近接力".to_string()
        };
        c.left(&title, cx, hy, 200.0, 18.0, 10.0, false, C_MUTE);
        if total > 0 {
            let bw = 56.0 * fsc;
            hits.clear_hist = Rect::new(cx + cw - bw, hy - 3.0, bw, 24.0 * fsc);
            btn_ghost(c, hits.clear_hist, "清空", hover == H_CLEARH, false);
        }

        let hh = 38.0 * fsc;
        // 跟「清空」按钮拉开：按钮底在小字时约到 hy+21，字号大了会更高
        let top = hy + (24.0 * fsc + 8.0).max(22.0);
        // 这一页只干一件事，列表直接铺到状态栏上方，不另外限高
        let avail = (foot_y - 12.0 - top).max(hh);
        // 图片那一类占四行高度，缩略图才看得清；
        // 但如果差一点点就能多塞一张，就把图片行压到一半，别让底下空一大片
        let pich0 = hh * 4.0;
        let pich = if avail < pich0 * 2.0 && avail > pich0 * 1.4 {
            avail / 2.0
        } else {
            pich0
        };
        let row_h = |kind: u8, has_pic: bool| -> f32 {
            if kind == 4 && has_pic {
                pich
            } else {
                hh
            }
        };
        if total == 0 {
            // 空的时候给一句说明，别留一大片空白
            let box_r = Rect::new(cx, top, cw, 96.0);
            c.round(box_r.x, box_r.y, box_r.w, box_r.h, 10.0, C_WHITE);
            c.round_line(box_r.x + 0.5, box_r.y + 0.5, box_r.w - 1.0, box_r.h - 1.0, 10.0, C_LINE, 1.0);
            c.center(
                "还没有接力记录",
                box_r.x,
                box_r.y + 30.0,
                box_r.w,
                20.0,
                11.0,
                false,
                C_MUTE,
            );
            c.center(
                "手机复制文字、或从别的 App 打开链接，就会记在这里",
                box_r.x,
                box_r.y + 54.0,
                box_r.w,
                20.0,
                10.0,
                false,
                C_MUTE,
            );
        } else {
            // 滚动按像素算：一格永远是同一段距离，不随行高、条目多少变。
            // 到底就是最后一条贴着卡片下边，下面不留空白
            let total_h: f32 = hist
                .iter()
                .map(|h| row_h(h.kind, !h.url.is_empty()))
                .sum();
            let max_scroll = (total_h - avail).max(0.0);
            let sc = (*app.hist_scroll.lock().unwrap()).clamp(0.0, max_scroll);
            *app.hist_scroll.lock().unwrap() = sc;
            // 从「顶部去掉 sc」的位置往下排，整行落在视区外的跳过，
            // 剩半行也画，多出来的靠 clip 裁掉
            let mut ys: Vec<(usize, f32, f32)> = Vec::new();
            let mut yy = top - sc;
            for (i, h) in hist.iter().enumerate() {
                let rh = row_h(h.kind, !h.url.is_empty());
                if yy + rh <= top + 1.0 {
                    yy += rh;
                    continue;
                }
                if yy >= top + avail - 2.0 {
                    break;
                }
                ys.push((i, yy, rh));
                yy += rh;
                if ys.len() >= 10 {
                    break;
                }
            }
            let hl = Rect::new(cx, top, cw, avail);
            let mut map = [0usize; 10];
            let mut picmap = [false; 10];
            c.round(hl.x, hl.y, hl.w, hl.h, 10.0, C_WHITE);
            c.round_line(hl.x + 0.5, hl.y + 0.5, hl.w - 1.0, hl.h - 1.0, 10.0, C_LINE, 1.0);
            // 最后一行可能只露出一半，超出卡片的部分裁掉，别画到状态栏上
            c.clip(hl.x + 1.0, hl.y + 1.0, hl.w - 2.0, hl.h - 2.0);
            for (vi, (i, y, rh)) in ys.iter().enumerate() {
                let h = &hist[*i];
                let y = *y;
                let rh = *rh;
                if vi > 0 {
                    c.fill(hl.x + 14.0, y, hl.w - 28.0, 1.0, C_SOFT);
                }
                let has_pic = h.kind == 4 && !h.url.is_empty();
                // 每一行都是三列：左边元信息（时间 / 类型 / 来源）、中间内容、右侧按钮。
                // 图片行的缩略图也放在「内容」那一列，跟文字行的文字同一个起点
                // 时间带年月日时分秒（19 个字符），字号降到 9.5 才塞得进 108 宽
                let lane_x = hl.x + 16.0 + 186.0 * fsc;
                let (meta_x, meta_y, meta_h) = (hl.x + 16.0, y, rh);
                c.left(&h.t, meta_x, meta_y, 108.0 * fsc, meta_h, 9.5, false, C_MUTE);
                let kind = match h.kind {
                    1 => "链接",
                    2 => "验证码",
                    3 => "通知",
                    4 => "图片",
                    _ => "剪贴板",
                };
                c.left(kind, meta_x + 112.0 * fsc, meta_y, 42.0 * fsc, meta_h, 10.0, false, C_DIM);
                // 只写来源（内容从哪台设备过来的），比「手机→电脑」省一半宽度
                let from = if h.dir == 1 { "电脑" } else { "手机" };
                c.left(from, meta_x + 158.0 * fsc, meta_y, 26.0 * fsc, meta_h, 10.0, false, C_MUTE);
                // 文字类都能复制，链接类（或内容本身是链接）还能打开；
                // 图片是本地缓存文件，只给「打开」
                let can_copy = h.kind != 4 && !h.full.is_empty();
                let open_target: Option<String> = match h.kind {
                    4 => (!h.url.is_empty()).then(|| h.url.clone()),
                    2 => None,
                    1 => {
                        if h.url.is_empty() {
                            engine::pick_link(&h.full)
                        } else {
                            Some(h.url.clone())
                        }
                    }
                    _ => engine::pick_link(&h.full),
                };
                let can_open = open_target.is_some();
                let bw = 52.0 * fsc;
                let bh = 24.0 * fsc;
                let by = y + (rh - bh) / 2.0;
                let copy_r = Rect::new(hl.x + hl.w - 12.0 - bw, by, bw, bh);
                // 只有一个按钮的时候它自己站最右边，别白占一格宽度
                let open_r = if can_copy {
                    Rect::new(copy_r.x - 8.0 - bw, by, bw, bh)
                } else {
                    Rect::new(copy_r.x, by, bw, bh)
                };
                let text_right = if can_open && can_copy {
                    open_r.x - 10.0
                } else if can_open || can_copy {
                    copy_r.x - 10.0
                } else {
                    hl.x + hl.w - 16.0
                };
                let mut tx = lane_x;
                let mut ty = y;
                let mut th = rh;
                let mut body_r = Rect::new(lane_x, y, 0.0, 0.0);
                if has_pic {
                    // 缩略图占满内容列，但别压到右边按钮
                    let cap = (text_right - lane_x - 8.0).max(60.0);
                    let side = (rh - 20.0 * fsc).min(cap / 0.78).max(60.0);
                    // 手机截图多是竖的，缩略图也竖着放，比正方形看得清
                    let iw = side * 0.78;
                    let ir = Rect::new(lane_x, y + (rh - side) / 2.0, iw, side);
                    body_r = ir;
                    c.round(ir.x - 1.0, ir.y - 1.0, ir.w + 2.0, ir.h + 2.0, 4.0, C_SOFT);
                    if !c.image(&h.url, ir.x, ir.y, ir.w, ir.h) {
                        c.round(ir.x, ir.y, ir.w, ir.h, 4.0, C_SOFT);
                    }
                }
                let tw = (text_right - tx).max(40.0);
                if !has_pic {
                    body_r = Rect::new(tx, y, tw, rh);
                }
                // 手机那边复制来的内容常带换行，列表里压成一行显示，原文进气泡看
                // 图片行没有正文，正文那格留给缩略图
                let shown: String = if has_pic {
                    String::new()
                } else {
                    h.text
                        .split(|ch: char| ch.is_whitespace())
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ")
                };
                if !shown.is_empty() {
                    c.text(
                        &shown,
                        tx,
                        ty,
                        tw,
                        th,
                        11.0,
                        false,
                        C_TEXT,
                        AL_LEFT,
                        VA_MID,
                        false,
                        true,
                    );
                }
                if can_open {
                    hits.open_hist[vi] = open_r;
                    btn_ghost(c, open_r, "打开", hover == H_OPENH0 + vi as u8, false);
                }
                if can_copy {
                    hits.copy_hist[vi] = copy_r;
                    btn_ghost(c, copy_r, "复制", hover == H_COPYH0 + vi as u8, false);
                }
                hits.hist_row[vi] = Rect::new(hl.x, y, hl.w, rh);
                map[vi] = *i;
                picmap[vi] = has_pic;
                hits.hist_body[vi] = body_r;
                // 一行放不下（会走省略号）或者原文比摘要长，都算「有更多内容等着看」
                let line_h = 11.0 * fsc * 1.55;
                hits.hist_clip[vi] = !has_pic && c.wrap_h(&shown, 11.0, false, tw) > line_h;
            }
            c.unclip();
            *app.hist_map.lock().unwrap() = map;
            *app.hist_pic.lock().unwrap() = picmap;
            // 鼠标在某一行停住，就把这条被截断的内容完整浮出来
            let tt = *app.tt.lock().unwrap();
            if tt.0 > 0 && tt.4 {
                let ri = tt.0 - 1;
                if let Some(g) = ys.get(ri) {
                    if let Some(h) = hist.get(g.0) {
                        let body = if h.full.is_empty() {
                            h.text.clone()
                        } else {
                            h.full.clone()
                        };
                        // 图片行正文让位给缩略图，文件大小这些信息挂到气泡里看
                        let more = if h.kind == 4 {
                            !h.text.is_empty()
                        } else {
                            hits.hist_clip.get(ri).copied().unwrap_or(false)
                                || h.full.chars().count() > h.text.chars().count()
                        };
                        if more && !body.is_empty() {
                            draw_hist_tip(c, hl.x, hl.w, tt.1, tt.2, foot_y, &body);
                        }
                    }
                }
            }
            // 内容比可视区高时，右侧给一条细滚动条，让人知道还能往下翻
            if max_scroll > 0.5 {
                let rail = Rect::new(hl.x + hl.w - 5.0, hl.y + 8.0, 2.0, hl.h - 16.0);
                c.round(rail.x, rail.y, rail.w, rail.h, 1.0, C_SOFT);
                let frac = (avail / total_h).clamp(0.05, 1.0);
                let kh = (rail.h * frac).max(16.0);
                let pos = (rail.h - kh) * (sc / max_scroll);
                c.round(rail.x, rail.y + pos, rail.w, kh, 1.0, C_MUTE);
            }
        }
    }

    // 状态栏：槽里有话就画那句话；槽空着的时候，连接中就把「正在连接 X…」显示出来。
    // 这样它既不占着槽把别的消息挡住，也一直看得见
    draw_status_bar(app, c, side_w, vw, vh);

    // 设备卡悬浮气泡
    if hover == H_DEVICE && connected {
        let user = app.sh.phone_user.lock().unwrap().clone();
        let ip = app.sh.ip.lock().unwrap().clone();
        let dev = app.sh.phone_name.lock().unwrap().clone();
        let b = Rect::new(12.0, card.y + card.h + 8.0, 200.0, 78.0);
        c.round(b.x, b.y, b.w, b.h, 8.0, C_WHITE);
        c.round_line(b.x + 0.5, b.y + 0.5, b.w - 1.0, b.h - 1.0, 8.0, C_LINE, 1.0);
        let line = |c: &mut Canvas, y: f32, k: &str, v: &str| {
            c.left(k, b.x + 12.0, y, 44.0, 18.0, 10.0, false, C_MUTE);
            c.left(v, b.x + 58.0, y, b.w - 70.0, 18.0, 10.5, false, C_TEXT);
        };
        line(c, b.y + 10.0, "设备", if dev.is_empty() { "—" } else { &dev });
        line(c, b.y + 30.0, "账号", if user.is_empty() { "—" } else { &user });
        line(c, b.y + 50.0, "地址", if ip.is_empty() { "—" } else { &ip });
    }

    // 账号卡点开后的「退出登录」：浮在设备卡上面，所以放到最后画
    draw_acct_menu(app, c, hits, side_w, hover);

    // 清空前的二次确认：接力记录删了就找不回来，顺带把图片缓存也清掉；
    // 最近传输只清列表，磁盘上的文件一个不动
    if *app.confirm.lock().unwrap() {
        let rows_mode = *app.confirm_rows.lock().unwrap();
        let (title, how, second, second_hot) = if rows_mode {
            let n = app.rows.lock().map(|r| r.len()).unwrap_or(0);
            (
                "清空最近传输？".to_string(),
                format!("将清掉这张列表里的 {n} 条记录，任务接力的记录不受影响。"),
                "只清记录，接收目录里的文件一个都不删，还在原来的位置。".to_string(),
                false,
            )
        } else {
            let n = app.sh.hist.lock().map(|h| h.len()).unwrap_or(0);
            let pn = engine::pic_cache_count();
            let how = if n > 0 {
                format!("将删除全部 {n} 条记录，手机和电脑两边的接力历史一起清空。")
            } else {
                "当前没有接力记录。".to_string()
            };
            let pic_line = if pn > 0 {
                format!("图片接力缓存里的 {pn} 张图片也会一起删掉，删了找不回来。")
            } else {
                "图片接力缓存是空的。".to_string()
            };
            ("清空接力记录？".to_string(), how, pic_line, true)
        };
        // 整窗压一层灰，先让下面这层「退后」
        c.fill_alpha(0.0, 0.0, vw, vh, 0x000000, 0.28);
        // 框的大小按文案实际折行后的高度算，字号调大也不会两行叠在一起
        let dw = (384.0 * fsc).min(vw - 60.0).max(300.0);
        let inner_w = dw - 44.0;
        let title_h = 24.0 * fsc;
        let h1 = c.wrap_h(&how, 10.5, false, inner_w);
        let h2 = c.wrap_h(&second, 10.5, false, inner_w);
        let dh = 18.0 + title_h + 10.0 + h1 + 8.0 + h2 + 26.0 + 32.0 + 18.0;
        let d = Rect::new((vw - dw) / 2.0, ((vh - dh) / 2.0).max(20.0), dw, dh);
        c.round(d.x, d.y + 2.0, d.w, d.h, 12.0, 0xDDDDDD);
        c.round(d.x, d.y, d.w, d.h, 12.0, C_WHITE);
        c.round_line(d.x + 0.5, d.y + 0.5, d.w - 1.0, d.h - 1.0, 12.0, C_LINE, 1.0);
        c.left(&title, d.x + 22.0, d.y + 18.0, inner_w, title_h, 13.0, true, C_TEXT);
        c.text(
            &how,
            d.x + 22.0,
            d.y + 18.0 + title_h + 10.0,
            inner_w,
            h1,
            10.5,
            false,
            C_DIM,
            AL_LEFT,
            VA_TOP,
            true,
            false,
        );
        c.text(
            &second,
            d.x + 22.0,
            d.y + 18.0 + title_h + 10.0 + h1 + 8.0,
            inner_w,
            h2,
            10.5,
            false,
            if second_hot { C_WARN } else { C_MUTE },
            AL_LEFT,
            VA_TOP,
            true,
            false,
        );
        let bw = 92.0;
        let bh = 32.0;
        let by = d.y + d.h - 20.0 - bh;
        hits.cfm_no = Rect::new(d.x + d.w - 22.0 - bw - 10.0 - bw, by, bw, bh);
        hits.cfm_ok = Rect::new(d.x + d.w - 22.0 - bw, by, bw, bh);
        btn_ghost(c, hits.cfm_no, "取消", hover == H_CFM_NO, false);
        // 「清空」是危险操作，给个实心红
        let hot = hover == H_CFM_OK;
        c.round(
            hits.cfm_ok.x,
            hits.cfm_ok.y,
            hits.cfm_ok.w,
            hits.cfm_ok.h,
            8.0,
            if hot { 0xC9302C } else { 0xE0453F },
        );
        c.center("清空", hits.cfm_ok.x, hits.cfm_ok.y, hits.cfm_ok.w, hits.cfm_ok.h, 11.0, false, C_WHITE);
    }

    // 窗口外沿细线（无系统边框时给一点边界感）
    c.round_line(0.5, 0.5, vw - 1.0, vh - 1.0, 0.0, C_LINE, 1.0);
}

unsafe fn paint_main(app: &mut App) {
    let mut ps = std::mem::zeroed::<PAINTSTRUCT>();
    let hdc = BeginPaint(app.hwnd, &mut ps);
    let (pw, ph) = client_px(app.hwnd);
    let dpi = app.dpi as f32;
    let mut cv = app.canvas.take();
    if cv.is_none() {
        cv = Canvas::new(app.hwnd as isize, dpi, pw, ph);
    }
    if let Some(c) = cv.as_mut() {
        c.resize(pw, ph);
        // 设置里选的字号在这一处生效，界面里所有文字都按它整体缩放
        c.set_fscale(
            app.sh.cfg.lock().map(|g| g.font).unwrap_or(engine::FONT_DEFAULT) / engine::FONT_BASE,
        );
        let mut hits = Hits::default();
        if c.begin(C_WHITE) {
            draw_main(app, c, &mut hits);
            c.end();
        }
        *app.hit.lock().unwrap() = hits;
    }
    app.canvas = cv;
    let _ = hdc;
    EndPaint(app.hwnd, &ps);
}

// ---------------- 发送 ----------------

/// 图片「保存」：弹另存为，用户自己挑位置；取消就返回 None
unsafe fn save_pic_as(hwnd: HWND, staged: &str) -> Option<PathBuf> {
    let src = PathBuf::from(staged);
    if !src.is_file() {
        return None;
    }
    let name = src
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "手机图片.jpg".to_string());
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_else(|| "jpg".to_string());
    let mut buf = vec![0u16; 1024];
    for (i, ch) in name.encode_utf16().take(buf.len() - 1).enumerate() {
        buf[i] = ch;
    }
    let filter: Vec<u16> = format!("图片文件\0*.{ext}\0所有文件\0*.*\0\0")
        .encode_utf16()
        .collect();
    let def_ext: Vec<u16> = format!("{ext}\0").encode_utf16().collect();
    let title = wide("保存图片");
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFilter: filter.as_ptr(),
        lpstrFile: buf.as_mut_ptr(),
        nMaxFile: buf.len() as u32,
        lpstrTitle: title.as_ptr(),
        lpstrDefExt: def_ext.as_ptr(),
        Flags: OFN_EXPLORER | OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..std::mem::zeroed()
    };
    if GetSaveFileNameW(&mut ofn) == 0 {
        return None;
    }
    let mut len = 0;
    while len < buf.len() && buf[len] != 0 {
        len += 1;
    }
    if len == 0 {
        return None;
    }
    let target = PathBuf::from(String::from_utf16_lossy(&buf[..len]));
    std::fs::copy(&src, &target).ok().map(|_| target)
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
    {
        let mut rows = app.rows.lock().unwrap();
        for f in &files {
            let name = f
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| f.display().to_string());
            let size = std::fs::metadata(f).map(|m| m.len()).unwrap_or(0);
            rows.insert(
                0,
                Row {
                    name,
                    size,
                    status: 0,
                    time: now_stamp(),
                    path: f.display().to_string(),
                },
            );
        }
        rows.truncate(20);
    }
    // 发送过程不另说一句：文件列表里那几行本来就是「发送中 / 完成 / 失败」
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

unsafe fn open_recv_dir(app: &App) {
    let _ = std::fs::create_dir_all(&app.recv_dir);
    std::process::Command::new("explorer").arg(app.recv_dir.clone()).spawn().ok();
}

/// 在资源管理器里打开文件所在目录，并把这个文件选中；
/// 文件已经被挪走或删了，就退一步只开父目录，父目录也没有才算失败
fn reveal_file(path: &str) -> bool {
    let p = std::path::Path::new(path);
    if p.is_file() {
        return std::process::Command::new("explorer")
            .arg(format!("/select,{}", p.display()))
            .spawn()
            .is_ok();
    }
    match p.parent() {
        Some(dir) if dir.exists() => {
            std::process::Command::new("explorer").arg(dir).spawn().is_ok()
        }
        _ => false,
    }
}

// ---------------- 注册表、托盘 ----------------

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

/// 取 exe 里编进去的图标（资源 id = 1），失败就退回系统默认图标。
unsafe fn app_icon(small: bool) -> HICON {
    let idx = if small { SM_CXSMICON } else { SM_CXICON };
    let cx = GetSystemMetrics(idx);
    let h = LoadImageW(
        GetModuleHandleW(std::ptr::null()),
        1 as *const u16,
        IMAGE_ICON,
        cx,
        cx,
        LR_DEFAULTCOLOR,
    );
    if h.is_null() {
        LoadIconW(std::ptr::null_mut(), IDI_APPLICATION)
    } else {
        h
    }
}

unsafe fn add_tray(hwnd: HWND) {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = app_icon(true);
    let mut i = 0;
    for c in "Vdrop 极简互传".encode_utf16() {
        if i < 127 {
            nid.szTip[i] = c;
            i += 1;
        }
    }
    Shell_NotifyIconW(NIM_ADD, &mut nid);
}

/// 某个 PID 的 exe 文件名，拿不到就写「?」
unsafe fn proc_name(pid: u32) -> String {
    if pid == 0 {
        return "系统".to_string();
    }
    let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
    if h.is_null() {
        return "?".to_string();
    }
    let mut buf = vec![0u16; 512];
    let mut len = buf.len() as u32;
    let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
    CloseHandle(h);
    if ok == 0 {
        return "?".to_string();
    }
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    Path::new(&full)
        .file_name()
        .map(|x| x.to_string_lossy().to_string())
        .unwrap_or(full)
}

/// 本机有哪些进程在监听这个 TCP 端口，返回「exe(PID)」。空 = 没人占
unsafe fn port_owners(port: u16) -> Vec<String> {
    let af: u32 = 2; // AF_INET
    let mut size: u32 = 0;
    GetExtendedTcpTable(
        std::ptr::null_mut(),
        &mut size,
        0,
        af,
        TCP_TABLE_OWNER_PID_LISTENER,
        0,
    );
    if size == 0 {
        return Vec::new();
    }
    let mut buf = vec![0u8; size as usize];
    let rc = GetExtendedTcpTable(
        buf.as_mut_ptr() as *mut _,
        &mut size,
        0,
        af,
        TCP_TABLE_OWNER_PID_LISTENER,
        0,
    );
    if rc != 0 {
        return Vec::new();
    }
    let n = *(buf.as_ptr() as *const u32) as usize;
    let rows = buf.as_ptr().add(4) as *const MIB_TCPROW_OWNER_PID;
    let mut out = Vec::new();
    for i in 0..n {
        let r = &*rows.add(i);
        let p = u16::from_be((r.dwLocalPort & 0xffff) as u16);
        if p != port {
            continue;
        }
        out.push(format!("{}({})", proc_name(r.dwOwningPid), r.dwOwningPid));
    }
    out
}

/// 官方客户端（pcsuite）现在有没有进程在跑
unsafe fn official_procs() -> Vec<String> {
    let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
    if snap == INVALID_HANDLE_VALUE {
        return Vec::new();
    }
    let mut e: PROCESSENTRY32W = std::mem::zeroed();
    e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut out = Vec::new();
    if Process32FirstW(snap, &mut e) != 0 {
        loop {
            let end = e.szExeFile.iter().position(|&x| x == 0).unwrap_or(0);
            let name = String::from_utf16_lossy(&e.szExeFile[..end]);
            let low = name.to_ascii_lowercase();
            if low.contains("pcsuite") {
                out.push(format!("{name}({})", e.th32ProcessID));
            }
            if Process32NextW(snap, &mut e) == 0 {
                break;
            }
        }
    }
    CloseHandle(snap);
    out
}

/// 现算一遍诊断：端口、官方客户端、到手机、手机叫醒端口
fn diag_collect(sh: &engine::Shared) -> Vec<(String, String, u8)> {
    let mut v: Vec<(String, String, u8)> = Vec::new();
    unsafe {
        // 这两个是官方客户端在 PC 侧的 relay 端口，被它占着时手机可能把接力推给它
        for port in [8904u16, 8903] {
            let who = port_owners(port);
            if who.is_empty() {
                v.push((format!("本机 {port}"), "空闲".to_string(), 0));
            } else {
                v.push((format!("本机 {port}"), format!("被 {} 占着", who.join("、")), 2));
            }
        }
        let off = official_procs();
        if off.is_empty() {
            v.push(("官方客户端".to_string(), "没在运行".to_string(), 0));
        } else {
            v.push((
                "官方客户端".to_string(),
                format!("在运行：{}", off.join("、")),
                1,
            ));
        }
    }
    let ip = sh.ip.lock().map(|x| x.clone()).unwrap_or_default();
    let (nic, nic_hw, nic_ip) = engine::lan_iface(&ip);
    if nic_ip.is_empty() {
        v.push(("网络".to_string(), "没认出来".to_string(), 2));
    } else {
        // 左边那串是 Windows 的网络连接名（WLAN 之类），后面跟上网卡硬件名，一眼能对上设备管理器
        let mut parts: Vec<String> = Vec::new();
        if !nic.is_empty() {
            parts.push(nic.clone());
        }
        if !nic_hw.is_empty() && nic_hw != nic {
            parts.push(nic_hw);
        }
        parts.push(nic_ip.clone());
        v.push(("网络".to_string(), parts.join(" · "), 0));
    }
    if ip.is_empty() {
        v.push(("到手机".to_string(), "没连".to_string(), 2));
        v.push((
            "手机 10191".to_string(),
            "没连手机，先连上再看".to_string(),
            1,
        ));
    } else {
        v.push(("到手机".to_string(), format!("已连 {ip}"), 0));
        if engine::probe_phone(&ip) {
            v.push(("手机 10191".to_string(), "应答".to_string(), 0));
        } else {
            v.push((
                "手机 10191".to_string(),
                "连不上：手机没开设备互联，或不在同一网络".to_string(),
                2,
            ));
        }
    }
    v.push((
        "vdrop 自身".to_string(),
        "不监听端口；主动连手机 10380，连接靠这条长连接保持".to_string(),
        0,
    ));
    v
}

/// 重启自己：直接起一个新进程，不经过 cmd。
/// 新进程带 `--restart`，由它自己等旧进程退出、把单实例锁让出来之后再接着跑。
/// 走 CreateProcessW，命令行是 UTF-16，路径里的空格、中文、& 都不会被当成语法。
fn restart_app() {
    let Ok(exe) = std::env::current_exe() else { return };
    let _ = std::process::Command::new(&exe).arg("--restart").spawn();
    unsafe { PostQuitMessage(0) };
}

/// 把主窗口叫到最前面，并拿到键盘焦点。托盘双击、以及再次启动程序都走这里。
/// 最小化就还原、隐藏就显示；本来就在最前面就只把焦点给回去；
/// 被别的窗口挡着时，先用一次 TOPMOST → NOTOPMOST 把窗口抬起来，
/// 绕开系统那条「后台进程不许随便抢前台」的限制。
unsafe fn bring_to_front(hwnd: HWND) {
    if IsIconic(hwnd) != 0 {
        ShowWindow(hwnd, SW_RESTORE);
    } else {
        ShowWindow(hwnd, SW_SHOW);
    }

    if GetForegroundWindow() == hwnd {
        SetFocus(hwnd);
        return;
    }

    SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
    );
    SetWindowPos(
        hwnd,
        HWND_NOTOPMOST,
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
    );
    SetForegroundWindow(hwnd);
    BringWindowToTop(hwnd);
    SetActiveWindow(hwnd);
    SetFocus(hwnd);

    // 后台进程直接抢前台常被系统的前台锁拒掉：窗口已经抬到最上层，但键盘焦点没跟过来。
    // 临时挂到当前前台线程的输入队列上再抢一次，抢完立刻脱开，不改变两个线程之后的行为。
    let fg = GetForegroundWindow();
    if fg != hwnd && !fg.is_null() {
        let mut fg_pid: u32 = 0;
        let fg_tid = GetWindowThreadProcessId(fg, &mut fg_pid);
        let my_tid = GetCurrentThreadId();
        if fg_tid != 0 && fg_tid != my_tid {
            AttachThreadInput(my_tid, fg_tid, 1);
            SetForegroundWindow(hwnd);
            BringWindowToTop(hwnd);
            SetActiveWindow(hwnd);
            SetFocus(hwnd);
            AttachThreadInput(my_tid, fg_tid, 0);
        }
    }
}

unsafe fn tray_menu(app_ptr: *mut App) {
    let app = &*app_ptr;
    let menu = CreatePopupMenu();
    let m1 = wide("显示设置");
    let m2 = wide("发送文件到手机…");
    let m3 = wide("打开接收目录");
    let m4 = wide("退出");
    let m5 = wide("重启应用");
    AppendMenuW(menu, MF_STRING, 1, m1.as_ptr());
    AppendMenuW(menu, MF_STRING, 2, m2.as_ptr());
    AppendMenuW(menu, MF_STRING, 3, m3.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(menu, MF_STRING, 5, m5.as_ptr());
    AppendMenuW(menu, MF_STRING, 4, m4.as_ptr());
    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    SetForegroundWindow(app.hwnd);
    let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, app.hwnd, std::ptr::null());
    DestroyMenu(menu);
    match cmd {
        1 => {
            ShowWindow(app.hwnd, SW_SHOW);
            SetForegroundWindow(app.hwnd);
            *app.page.lock().unwrap() = 1;
            InvalidateRect(app.hwnd, std::ptr::null(), 0);
        }
        2 => {
            let files = pick_files(app.hwnd);
            do_send(app_ptr, files);
        }
        3 => open_recv_dir(app),
        // 官方客户端跑过之后端口可能被它占着，重启一次能把连接状态理干净
        5 => {
            restart_app();
            PostQuitMessage(0);
        }
        4 => PostQuitMessage(0),
        _ => {}
    }
}

// ---------------- 内联改名输入框 ----------------

unsafe fn make_font_raw(dpi: u32, size: i32, weight: i32) -> HFONT {
    let name = wide("Microsoft YaHei UI");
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

unsafe extern "system" fn edit_sub(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_KEYDOWN {
        let vk = wp as u32;
        if vk == VK_RETURN as u32 {
            SendMessageW(GetParent(hwnd), WM_COMMAND, ID_NAME_OK as usize, hwnd as isize);
            return 0;
        }
        if vk == VK_ESCAPE as u32 {
            SendMessageW(GetParent(hwnd), WM_COMMAND, ID_NAME_CANCEL as usize, hwnd as isize);
            return 0;
        }
    }
    let old = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    let f: WNDPROC = std::mem::transmute(old);
    CallWindowProcW(f, hwnd, msg, wp, lp)
}

unsafe fn commit_name(app: &App, text: &str) {
    let v = text.trim().to_string();
    let v = if v.is_empty() { engine::default_name() } else { v.chars().take(24).collect::<String>() };
    {
        let mut c = app.sh.cfg.lock().unwrap();
        c.name = v.clone();
        c.save();
    }
    set_tip(app, format!("电脑名已改为 {v}（下次连接生效）"));
    InvalidateRect(app.hwnd, std::ptr::null(), 0);
}

// ---------------- 改名弹窗 ----------------

const DW: f32 = 380.0;
const DH: f32 = 200.0;

struct NameDlg {
    app: *mut App,
    edit: HWND,
    canvas: Option<Canvas>,
    dpi: u32,
    hover: u8,
}

const HD_CLOSE: u8 = 1;
const HD_OK: u8 = 2;
const HD_CANCEL: u8 = 3;

fn dlg_layout() -> (Rect, Rect, Rect, Rect) {
    (
        Rect::new(DW - 44.0, 0.0, 44.0, TITLE_H),
        Rect::new(24.0, 74.0, DW - 48.0, 38.0),
        Rect::new(DW - 24.0 - 88.0, DH - 52.0, 88.0, 32.0),
        Rect::new(DW - 24.0 - 88.0 - 8.0 - 88.0, DH - 52.0, 88.0, 32.0),
    )
}

fn dlg_draw(d: &mut NameDlg, c: &mut Canvas) {
    let (close, er, ok, cancel) = dlg_layout();
    c.fill(0.0, 0.0, DW, DH, C_WHITE);
    c.left("更改电脑名称", 24.0, 0.0, 240.0, TITLE_H, 13.0, true, C_TEXT);
    if d.hover == HD_CLOSE {
        c.fill(close.x, close.y, close.w, close.h, C_CLOSE_HOT);
    }
    let xc = close.x + 22.0;
    let yc = 22.0;
    let cx_col = if d.hover == HD_CLOSE { C_WHITE } else { C_DIM };
    c.line(xc - 5.0, yc - 5.0, xc + 5.0, yc + 5.0, cx_col, 1.3);
    c.line(xc + 5.0, yc - 5.0, xc - 5.0, yc + 5.0, cx_col, 1.3);
    c.fill(0.0, TITLE_H - 1.0, DW, 1.0, C_LINE);

    c.left("电脑名称", 24.0, 46.0, 200.0, 22.0, 10.5, false, C_MUTE);
    // 输入框由子窗口自己画，这里只描一圈边
    c.round(er.x - 1.0, er.y - 1.0, er.w + 2.0, er.h + 2.0, 7.0, C_WHITE);
    c.round_line(er.x - 0.5, er.y - 0.5, er.w + 1.0, er.h + 1.0, 7.0, C_LINE, 1.0);
    c.left(
        "手机连接时显示这个名字，最多 24 个字，下次连接生效",
        24.0,
        er.y + er.h + 8.0,
        DW - 48.0,
        20.0,
        10.0,
        false,
        C_DIM,
    );

    btn_ghost(c, cancel, "取消", d.hover == HD_CANCEL, false);
    btn_primary(c, ok, "确定", true, d.hover == HD_OK);
}

unsafe fn dlg_paint(hwnd: HWND) {
    let mut ps = std::mem::zeroed::<PAINTSTRUCT>();
    let _hdc = BeginPaint(hwnd, &mut ps);
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut NameDlg;
    if !ptr.is_null() {
        let d = &mut *ptr;
        let (pw, ph) = client_px(hwnd);
        let dpi = d.dpi as f32;
        let mut cv = d.canvas.take();
        if cv.is_none() {
            cv = Canvas::new(hwnd as isize, dpi, pw, ph);
        }
        if let Some(c) = cv.as_mut() {
            c.resize(pw, ph);
            if c.begin(C_WHITE) {
                dlg_draw(d, c);
                c.end();
            }
        }
        d.canvas = cv;
    }
    EndPaint(hwnd, &ps);
}

unsafe fn dlg_confirm(hwnd: HWND) {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut NameDlg;
    if ptr.is_null() {
        return;
    }
    let d = &*ptr;
    let mut buf = [0u16; 128];
    let n = GetWindowTextW(d.edit, buf.as_mut_ptr(), buf.len() as i32);
    let v = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
    commit_name(&*d.app, &v);
    DestroyWindow(hwnd);
}

unsafe extern "system" fn name_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut NameDlg;
    match msg {
        WM_NCCALCSIZE => {
            if wp != 0 {
                return 0;
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_NCHITTEST => {
            let x = (lp & 0xffff) as i16 as i32;
            let y = ((lp >> 16) & 0xffff) as i16 as i32;
            let mut pt = POINT { x, y };
            ScreenToClient(hwnd, &mut pt);
            let dpi = if ptr.is_null() { 96 } else { (*ptr).dpi };
            let scale = dpi as f32 / 96.0;
            let dx = pt.x as f32 / scale;
            let dy = pt.y as f32 / scale;
            let (close, _, _, _) = dlg_layout();
            if dy < TITLE_H && !close.has(dx, dy) {
                return HTCAPTION as LRESULT;
            }
            HTCLIENT as LRESULT
        }
        WM_CREATE => {
            let cs = &*(lp as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            let d = &mut *(cs.lpCreateParams as *mut NameDlg);
            let dpi = GetDpiForWindow(hwnd);
            d.dpi = if dpi == 0 { 96 } else { dpi };
            let (_, er, _, _) = dlg_layout();
            let scale = d.dpi as f32 / 96.0;
            let app_ref: &App = &*d.app;
            let cur = app_ref.sh.cfg.lock().map(|c| c.name.clone()).unwrap_or_default();
            let e = CreateWindowExW(
                0,
                wide("EDIT").as_ptr(),
                wide(&cur).as_ptr(),
                WS_CHILD | WS_VISIBLE | ES_AUTOHSCROLL as u32 | ES_LEFT as u32,
                (er.x * scale).round() as i32,
                (er.y * scale).round() as i32,
                (er.w * scale).round() as i32,
                (er.h * scale).round() as i32,
                hwnd,
                ID_NAME_OK as usize as *mut core::ffi::c_void,
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            if !e.is_null() {
                let font = make_font_raw(d.dpi, 13, FW_NORMAL as i32);
                SendMessageW(e, WM_SETFONT, font as usize, 1);
                let orig = GetWindowLongPtrW(e, GWLP_WNDPROC);
                SetWindowLongPtrW(e, GWLP_USERDATA, orig);
                SetWindowLongPtrW(e, GWLP_WNDPROC, edit_sub as *const () as usize as isize);
                d.edit = e;
                SetFocus(e);
                SendMessageW(e, windows_sys::Win32::UI::Controls::EM_SETSEL, 0, -1);
            }
            0
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            dlg_paint(hwnd);
            0
        }
        WM_COMMAND => {
            let id = (wp & 0xffff) as i32;
            let notif = ((wp >> 16) & 0xffff) as u32;
            // 编辑框自己的通知（获得焦点、内容变化）不能当成确定
            if notif == 0 {
                if id == ID_NAME_OK {
                    dlg_confirm(hwnd);
                } else if id == ID_NAME_CANCEL {
                    DestroyWindow(hwnd);
                }
            }
            0
        }
        WM_MOUSEMOVE => {
            if !ptr.is_null() {
                let d = &mut *ptr;
                let scale = d.dpi as f32 / 96.0;
                let x = (lp & 0xffff) as i16 as i32 as f32 / scale;
                let y = ((lp >> 16) & 0xffff) as i16 as i32 as f32 / scale;
                let (close, _, ok, cancel) = dlg_layout();
                let hv = if close.has(x, y) {
                    HD_CLOSE
                } else if ok.has(x, y) {
                    HD_OK
                } else if cancel.has(x, y) {
                    HD_CANCEL
                } else {
                    0
                };
                if hv != d.hover {
                    d.hover = hv;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            0
        }
        WM_LBUTTONDOWN => {
            if ptr.is_null() {
                return 0;
            }
            let d = &mut *ptr;
            let scale = d.dpi as f32 / 96.0;
            let x = (lp & 0xffff) as i16 as i32 as f32 / scale;
            let y = ((lp >> 16) & 0xffff) as i16 as i32 as f32 / scale;
            let (close, _, ok, cancel) = dlg_layout();
            if close.has(x, y) {
                DestroyWindow(hwnd);
            } else if ok.has(x, y) {
                dlg_confirm(hwnd);
            } else if cancel.has(x, y) {
                DestroyWindow(hwnd);
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            if !ptr.is_null() {
                let app = (*ptr).app;
                if !app.is_null() {
                    let mut slot = (*app).dlg.lock().unwrap();
                    if *slot == hwnd {
                        *slot = std::ptr::null_mut();
                    }
                    SetFocus((*app).hwnd);
                    InvalidateRect((*app).hwnd, std::ptr::null(), 0);
                }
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
    {
        let cur = *app.dlg.lock().unwrap();
        if !cur.is_null() && IsWindow(cur) != 0 {
            SetForegroundWindow(cur);
            return;
        }
    }
    let hinst = GetModuleHandleW(std::ptr::null());
    let cls = wide("VdropName");
    let mut wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(name_proc),
        hInstance: hinst,
        hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
        hbrBackground: std::ptr::null_mut(),
        lpszClassName: cls.as_ptr(),
        ..std::mem::zeroed()
    };
    RegisterClassW(&mut wc);

    let dpi = GetDpiForWindow(app.hwnd);
    let dpi = if dpi == 0 { 96 } else { dpi };
    let boxed = Box::new(NameDlg {
        app: app_ptr,
        edit: std::ptr::null_mut(),
        canvas: None,
        dpi,
        hover: 0,
    });
    let d = Box::into_raw(boxed);
    let scale = dpi as f32 / 96.0;
    let ww = (DW * scale).round() as i32;
    let wh = (DH * scale).round() as i32;
    let mut pr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    GetWindowRect(app.hwnd, &mut pr);
    let px = pr.left + ((pr.right - pr.left) - ww) / 2;
    let py = pr.top + ((pr.bottom - pr.top) - wh) / 2;
    let hwnd = CreateWindowExW(
        0,
        cls.as_ptr(),
        wide("更改电脑名称").as_ptr(),
        WS_OVERLAPPEDWINDOW & !WS_THICKFRAME & !WS_MAXIMIZEBOX,
        px,
        py,
        ww,
        wh,
        app.hwnd,
        std::ptr::null_mut(),
        hinst,
        d as *const core::ffi::c_void,
    );
    if hwnd.is_null() {
        drop(Box::from_raw(d));
        return;
    }
    SetWindowPos(
        hwnd,
        std::ptr::null_mut(),
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
    );
    *app.dlg.lock().unwrap() = hwnd;
    round_corners(hwnd);
    // 关键：窗口类样式里没有 WS_VISIBLE，必须显式 Show，否则弹窗只创建不显示
    ShowWindow(hwnd, SW_SHOW);
    UpdateWindow(hwnd);
    let ed = GetWindow(hwnd, 5); // GW_CHILD
    if !ed.is_null() {
        SetFocus(ed);
        SendMessageW(ed, windows_sys::Win32::UI::Controls::EM_SETSEL, 0, -1);
    }
    SetForegroundWindow(hwnd);
}

// ---------------- 选目录（电脑本地 / 手机远程，同一套自绘界面） ----------------

#[derive(Clone, Copy, PartialEq)]
enum PickMode {
    Local,
    Phone,
}

const PW: f32 = 560.0;
const PH: f32 = 470.0;

#[derive(Clone, Copy, Default)]
struct PLayout {
    close: Rect,
    list: Rect,
    up: Rect,
    ok: Rect,
    cancel: Rect,
    row_h: f32,
}

fn pl() -> PLayout {
    PLayout {
        close: Rect::new(PW - 44.0, 0.0, 44.0, TITLE_H),
        list: Rect::new(20.0, 96.0, PW - 40.0, 296.0),
        up: Rect::new(20.0, 430.0, 80.0, 32.0),
        cancel: Rect::new(PW - 100.0, 430.0, 80.0, 32.0),
        ok: Rect::new(PW - 220.0, 430.0, 110.0, 32.0),
        row_h: 32.0,
    }
}

struct Picker {
    app: *mut App,
    mode: PickMode,
    path: String,
    dirs: Vec<(String, String)>,
    loading: bool,
    err: String,
    scroll: usize,
    hover: i32,
    sel: i32,
    canvas: Option<Canvas>,
    dpi: u32,
}

fn local_parent(path: &str) -> String {
    let p = Path::new(path);
    match p.parent() {
        Some(x) if !x.as_os_str().is_empty() => x.display().to_string(),
        _ => path.to_string(),
    }
}

fn scan_local(path: &str) -> Result<Vec<(String, String)>, String> {
    let rd = std::fs::read_dir(path).map_err(|e| e.to_string())?;
    let mut v: Vec<(String, String)> = Vec::new();
    for e in rd.flatten() {
        if !e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let name = e.file_name().to_string_lossy().to_string();
        v.push((name, e.path().display().to_string()));
    }
    v.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    Ok(v)
}

unsafe fn picker_apply(hwnd: HWND, r: Result<Vec<(String, String)>, String>) {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Picker;
    if ptr.is_null() {
        return;
    }
    let p = &mut *ptr;
    p.loading = false;
    p.scroll = 0;
    p.sel = -1;
    p.hover = -1;
    match r {
        Ok(d) => {
            p.dirs = d;
            p.err.clear();
        }
        Err(e) => {
            p.dirs.clear();
            p.err = e;
        }
    }
    InvalidateRect(hwnd, std::ptr::null(), 0);
}

unsafe fn picker_reload(hwnd: HWND) {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Picker;
    if ptr.is_null() {
        return;
    }
    let p = &mut *ptr;
    p.loading = true;
    p.dirs.clear();
    p.err.clear();
    p.scroll = 0;
    p.sel = -1;
    p.hover = -1;
    InvalidateRect(hwnd, std::ptr::null(), 0);

    let path = p.path.clone();
    if p.mode == PickMode::Local {
        let r = scan_local(&path);
        picker_apply(hwnd, r);
    } else {
        let sh = Arc::clone(&p.app.as_ref().unwrap().sh);
        let target = hwnd as usize;
        std::thread::spawn(move || {
            let r = engine::list_dirs(&sh, &path);
            PostMessageW(target as HWND, WM_DIRS, Box::into_raw(Box::new(r)) as usize, 0);
        });
    }
}

fn picker_rows(_p: &Picker) -> i32 {
    let l = pl();
    let inner = l.list.h - 2.0;
    (inner / l.row_h).floor().max(1.0) as i32
}

fn picker_row_at(p: &Picker, x: f32, y: f32) -> i32 {
    let l = pl();
    if !l.list.has(x, y) {
        return -1;
    }
    let idx = p.scroll as i32 + ((y - l.list.y - 1.0) / l.row_h).floor() as i32;
    if idx >= 0 && (idx as usize) < p.dirs.len() {
        idx
    } else {
        -1
    }
}

fn picker_scroll_into_view(p: &mut Picker) {
    if p.sel < 0 {
        return;
    }
    let rows = picker_rows(p);
    if p.sel < p.scroll as i32 {
        p.scroll = p.sel as usize;
    } else if p.sel >= p.scroll as i32 + rows {
        p.scroll = (p.sel - rows + 1) as usize;
    }
}

unsafe fn picker_enter(hwnd: HWND, idx: i32) {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Picker;
    if ptr.is_null() {
        return;
    }
    let p = &mut *ptr;
    if idx < 0 {
        return;
    }
    if let Some((_, full)) = p.dirs.get(idx as usize).cloned() {
        p.path = full;
        picker_reload(hwnd);
    }
}

unsafe fn picker_up(hwnd: HWND) {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Picker;
    if ptr.is_null() {
        return;
    }
    let p = &mut *ptr;
    let np = if p.mode == PickMode::Local {
        local_parent(&p.path)
    } else {
        engine::parent_of(&p.path)
    };
    if np == p.path {
        return;
    }
    p.path = np;
    picker_reload(hwnd);
}

unsafe fn picker_confirm(hwnd: HWND) {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Picker;
    if ptr.is_null() {
        return;
    }
    let p = &mut *ptr;
    let app = &mut *p.app;
    let picked = p.path.clone();
    match p.mode {
        PickMode::Local => {
            if std::fs::create_dir_all(&picked).is_err() {
                set_tip(app, format!("无法使用目录 {picked}"));
                InvalidateRect(app.hwnd, std::ptr::null(), 0);
                return;
            }
            app.recv_dir = PathBuf::from(&picked);
            {
                let mut c = app.sh.cfg.lock().unwrap();
                c.recv_dir = picked.clone();
                c.save();
            }
            set_tip(app, format!("接收目录已改为 {picked}"));
        }
        PickMode::Phone => {
            {
                let mut c = app.sh.cfg.lock().unwrap();
                c.phone_dir = picked.clone();
                c.save();
            }
            *app.sh.phone_dir.lock().unwrap() = picked.clone();
            set_tip(app, format!("手机保存目录已改为 {picked}"));
        }
    }
    InvalidateRect(app.hwnd, std::ptr::null(), 0);
    DestroyWindow(hwnd);
}

fn picker_draw(p: &Picker, c: &mut Canvas) {
    let l = pl();
    c.fill(0.0, 0.0, PW, PH, C_WHITE);
    let title = if p.mode == PickMode::Phone { "选择手机保存目录" } else { "选择电脑接收目录" };
    c.left(title, 20.0, 0.0, 400.0, TITLE_H, 13.0, true, C_TEXT);
    let hot = l.close.has(p.hover as f32, 0.0) && p.hover >= 0;
    if hot {
        c.fill(l.close.x, l.close.y, l.close.w, l.close.h, C_CLOSE_HOT);
    }
    let xc = l.close.x + 22.0;
    let yc = 22.0;
    let col = if hot { C_WHITE } else { C_DIM };
    c.line(xc - 5.0, yc - 5.0, xc + 5.0, yc + 5.0, col, 1.3);
    c.line(xc + 5.0, yc - 5.0, xc - 5.0, yc + 5.0, col, 1.3);
    c.fill(0.0, TITLE_H - 1.0, PW, 1.0, C_LINE);

    c.text(
        &p.path,
        20.0,
        56.0,
        PW - 40.0,
        34.0,
        10.5,
        false,
        C_MUTE,
        AL_LEFT,
        VA_TOP,
        true,
        false,
    );

    c.round(l.list.x, l.list.y, l.list.w, l.list.h, 10.0, C_WHITE);
    c.round_line(l.list.x + 0.5, l.list.y + 0.5, l.list.w - 1.0, l.list.h - 1.0, 10.0, C_LINE, 1.0);

    if p.loading {
        c.center("读取中…", l.list.x, l.list.y + l.list.h / 2.0 - 12.0, l.list.w, 24.0, 11.0, false, C_MUTE);
    } else if !p.err.is_empty() {
        let msg = format!("读取失败：{}", p.err);
        c.center(&msg, l.list.x + 12.0, l.list.y + l.list.h / 2.0 - 12.0, l.list.w - 24.0, 24.0, 11.0, false, C_ERR);
    } else if p.dirs.is_empty() {
        c.center(
            "没有子目录，可直接选当前目录",
            l.list.x,
            l.list.y + l.list.h / 2.0 - 12.0,
            l.list.w,
            24.0,
            11.0,
            false,
            C_MUTE,
        );
    } else {
        let rows = picker_rows(p);
        for i in 0..rows {
            let idx = p.scroll as i32 + i;
            if idx as usize >= p.dirs.len() {
                break;
            }
            let y = l.list.y + 1.0 + i as f32 * l.row_h;
            if idx == p.sel {
                c.round(l.list.x + 6.0, y, l.list.w - 12.0, l.row_h, 6.0, C_ACCENT_SOFT);
            } else if idx == p.hover {
                c.round(l.list.x + 6.0, y, l.list.w - 12.0, l.row_h, 6.0, C_HOVER);
            }
            let fg = if idx == p.sel { C_ACCENT } else { C_TEXT };
            c.left(&p.dirs[idx as usize].0, l.list.x + 18.0, y, l.list.w - 48.0, l.row_h, 11.5, idx == p.sel, fg);
        }
        if p.dirs.len() > rows as usize {
            let track_x = l.list.x + l.list.w - 8.0;
            let track_y = l.list.y + 6.0;
            let track_h = l.list.h - 12.0;
            let th = ((rows as f32 / p.dirs.len() as f32) * track_h).max(20.0);
            let max_scroll = (p.dirs.len() - rows as usize) as f32;
            let off = if max_scroll > 0.0 { (p.scroll as f32 / max_scroll) * (track_h - th) } else { 0.0 };
            c.round(track_x, track_y + off, 3.0, th, 1.5, 0xC9C9CF);
        }
    }

    c.left("双击文件夹进入下一级", 20.0, 400.0, 300.0, 18.0, 10.0, false, C_MUTE);

    btn_ghost(c, l.up, "上一级", false, false);
    btn_ghost(c, l.ok, "选择此目录", false, true);
    btn_ghost(c, l.cancel, "取消", false, false);
}

unsafe fn picker_paint(hwnd: HWND) {
    let mut ps = std::mem::zeroed::<PAINTSTRUCT>();
    let _hdc = BeginPaint(hwnd, &mut ps);
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Picker;
    if !ptr.is_null() {
        let p = &mut *ptr;
        let (pw, ph) = client_px(hwnd);
        let dpi = p.dpi as f32;
        let mut cv = p.canvas.take();
        if cv.is_none() {
            cv = Canvas::new(hwnd as isize, dpi, pw, ph);
        }
        if let Some(c) = cv.as_mut() {
            c.resize(pw, ph);
            if c.begin(C_WHITE) {
                picker_draw(p, c);
                c.end();
            }
        }
        p.canvas = cv;
    }
    EndPaint(hwnd, &ps);
}

unsafe extern "system" fn picker_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Picker;
    match msg {
        WM_NCCALCSIZE => {
            if wp != 0 {
                return 0;
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_NCHITTEST => {
            let x = (lp & 0xffff) as i16 as i32;
            let y = ((lp >> 16) & 0xffff) as i16 as i32;
            let mut pt = POINT { x, y };
            ScreenToClient(hwnd, &mut pt);
            let dpi = if ptr.is_null() { 96 } else { (*ptr).dpi };
            let scale = dpi as f32 / 96.0;
            let dx = pt.x as f32 / scale;
            let dy = pt.y as f32 / scale;
            let l = pl();
            if dy < TITLE_H && !l.close.has(dx, dy) {
                return HTCAPTION as LRESULT;
            }
            HTCLIENT as LRESULT
        }
        WM_CREATE => {
            let cs = &*(lp as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            let p = &mut *(cs.lpCreateParams as *mut Picker);
            let dpi = GetDpiForWindow(hwnd);
            p.dpi = if dpi == 0 { 96 } else { dpi };
            0
        }
        WM_DPICHANGED => {
            if !ptr.is_null() {
                let dpi = (wp & 0xffff) as u32;
                let p = &mut *ptr;
                p.dpi = if dpi == 0 { 96 } else { dpi };
                if let Some(c) = p.canvas.as_mut() {
                    c.set_dpi(p.dpi as f32);
                }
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
            }
            0
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            picker_paint(hwnd);
            0
        }
        WM_SIZE => {
            if !ptr.is_null() {
                if let Some(c) = (*ptr).canvas.as_mut() {
                    let (pw, ph) = client_px(hwnd);
                    c.resize(pw.max(1), ph.max(1));
                }
            }
            0
        }
        WM_DIRS => {
            let r = Box::from_raw(wp as *mut Result<Vec<(String, String)>, String>);
            picker_apply(hwnd, *r);
            0
        }
        WM_KEYDOWN => {
            if ptr.is_null() {
                return 0;
            }
            let p = &mut *ptr;
            let vk = wp as u32;
            if vk == VK_ESCAPE as u32 {
                DestroyWindow(hwnd);
                return 0;
            }
            if vk == VK_RETURN as u32 {
                picker_confirm(hwnd);
                return 0;
            }
            if vk == VK_UP as u32 {
                if p.sel > 0 {
                    p.sel -= 1;
                } else if p.sel < 0 && !p.dirs.is_empty() {
                    p.sel = 0;
                }
                picker_scroll_into_view(p);
                InvalidateRect(hwnd, std::ptr::null(), 0);
            } else if vk == VK_DOWN as u32 {
                if (p.sel as usize + 1) < p.dirs.len() {
                    p.sel += 1;
                }
                picker_scroll_into_view(p);
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_MOUSEMOVE => {
            if ptr.is_null() {
                return 0;
            }
            let p = &mut *ptr;
            let scale = p.dpi as f32 / 96.0;
            let x = (lp & 0xffff) as i16 as i32 as f32 / scale;
            let y = ((lp >> 16) & 0xffff) as i16 as i32 as f32 / scale;
            let l = pl();
            let mut hv = picker_row_at(p, x, y);
            if hv < 0 && l.close.has(x, y) {
                hv = -2;
            }
            if hv != p.hover {
                p.hover = hv;
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_LBUTTONDOWN => {
            if ptr.is_null() {
                return 0;
            }
            let p = &mut *ptr;
            let scale = p.dpi as f32 / 96.0;
            let x = (lp & 0xffff) as i16 as i32 as f32 / scale;
            let y = ((lp >> 16) & 0xffff) as i16 as i32 as f32 / scale;
            let l = pl();
            if l.close.has(x, y) {
                DestroyWindow(hwnd);
                return 0;
            }
            if l.up.has(x, y) {
                picker_up(hwnd);
                return 0;
            }
            if l.ok.has(x, y) {
                picker_confirm(hwnd);
                return 0;
            }
            if l.cancel.has(x, y) {
                DestroyWindow(hwnd);
                return 0;
            }
            let idx = picker_row_at(p, x, y);
            if idx >= 0 {
                p.sel = idx;
                SetFocus(hwnd);
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_LBUTTONDBLCLK => {
            if ptr.is_null() {
                return 0;
            }
            let p = &mut *ptr;
            let scale = p.dpi as f32 / 96.0;
            let x = (lp & 0xffff) as i16 as i32 as f32 / scale;
            let y = ((lp >> 16) & 0xffff) as i16 as i32 as f32 / scale;
            let idx = picker_row_at(p, x, y);
            if idx >= 0 {
                picker_enter(hwnd, idx);
            }
            0
        }
        WM_MOUSEWHEEL => {
            if ptr.is_null() {
                return 0;
            }
            let p = &mut *ptr;
            let delta = ((wp >> 16) & 0xffff) as i16 as i32;
            let step = (delta / 120) * 3;
            let rows = picker_rows(p) as usize;
            let max = p.dirs.len().saturating_sub(rows);
            let want = p.scroll as i32 - step;
            p.scroll = want.clamp(0, max as i32) as usize;
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            if !ptr.is_null() {
                let app = (*ptr).app;
                if !app.is_null() {
                    let mut slot = (*app).pick.lock().unwrap();
                    if *slot == hwnd {
                        *slot = std::ptr::null_mut();
                    }
                }
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn open_picker(app_ptr: *mut App, mode: PickMode) {
    let app = &*app_ptr;
    {
        // 已经开着一个就先把它带到前面，别叠第二层
        let cur = *app.pick.lock().unwrap();
        if !cur.is_null() && IsWindow(cur) != 0 {
            SetForegroundWindow(cur);
            return;
        }
    }
    let hinst = GetModuleHandleW(std::ptr::null());
    let cls = wide("VdropPick");
    let mut wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
        lpfnWndProc: Some(picker_proc),
        hInstance: hinst,
        hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
        hbrBackground: std::ptr::null_mut(),
        lpszClassName: cls.as_ptr(),
        ..std::mem::zeroed()
    };
    RegisterClassW(&mut wc);

    let dpi = GetDpiForWindow(app.hwnd);
    let dpi = if dpi == 0 { 96 } else { dpi };
    let start = if mode == PickMode::Phone {
        app.sh.cfg.lock().unwrap().phone_dir.clone()
    } else {
        app.recv_dir.display().to_string()
    };
    let boxed = Box::new(Picker {
        app: app_ptr,
        mode,
        path: start,
        dirs: Vec::new(),
        loading: true,
        err: String::new(),
        scroll: 0,
        hover: -1,
        sel: -1,
        canvas: None,
        dpi,
    });
    let p = Box::into_raw(boxed);
    let scale = dpi as f32 / 96.0;
    let ww = (PW * scale).round() as i32;
    let wh = (PH * scale).round() as i32;
    let mut pr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    GetWindowRect(app.hwnd, &mut pr);
    let px = pr.left + ((pr.right - pr.left) - ww) / 2;
    let py = pr.top + ((pr.bottom - pr.top) - wh) / 2;
    let title = if mode == PickMode::Phone { "选择手机保存目录" } else { "选择电脑接收目录" };
    let hwnd = CreateWindowExW(
        0,
        cls.as_ptr(),
        wide(title).as_ptr(),
        WS_OVERLAPPEDWINDOW & !WS_THICKFRAME & !WS_MAXIMIZEBOX,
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
    SetWindowPos(
        hwnd,
        std::ptr::null_mut(),
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
    );
    picker_reload(hwnd);
    *app.pick.lock().unwrap() = hwnd;
    round_corners(hwnd);
    // 同样要显式显示，缺 WS_VISIBLE 时窗口只创建不出现
    ShowWindow(hwnd, SW_SHOW);
    UpdateWindow(hwnd);
    SetForegroundWindow(hwnd);
}

// ---------------- 主窗口过程 ----------------

// 窗口四角走系统圆角：Win11 才支持 DWMWA_WINDOW_CORNER_PREFERENCE，Win10 上属性不存在，忽略即可
unsafe fn round_corners(hwnd: HWND) {
    let lib = LoadLibraryW(wide("dwmapi.dll").as_ptr());
    if lib.is_null() {
        return;
    }
    if let Some(p) = GetProcAddress(lib, b"DwmSetWindowAttribute\0".as_ptr()) {
        let set: unsafe extern "system" fn(HWND, u32, *const core::ffi::c_void, u32) -> i32 =
            std::mem::transmute(p);
        let pref: i32 = 2; // DWMWCP_ROUND
        set(hwnd, 33, &pref as *const i32 as *const core::ffi::c_void, 4);
    }
}

unsafe fn resize_main_window(hwnd: HWND, dpi: u32) {
    let scale = dpi as f32 / 96.0;
    SetWindowPos(
        hwnd,
        std::ptr::null_mut(),
        0,
        0,
        (LOG_W * scale).round() as i32,
        (LOG_H * scale).round() as i32,
        SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
    );
}

// ---------------- 「来自手机链接」通知小窗 ----------------

const TW: f32 = 400.0;

const LT_CLOSE: u8 = 1;
const LT_OPEN: u8 = 2;
const LT_SAVE: u8 = 3;

#[derive(Clone, Copy, Default)]
struct TLayout {
    close: Rect,
    /// 主按钮：链接的「打开」、验证码的「复制」、图片的「查看」
    b1: Rect,
    /// 图片专属：「保存」
    b2: Rect,
    /// 图片预览区，点它等同「查看」
    pic: Rect,
}

fn t_layout(th: f32, kind: u8, pic: (f32, f32)) -> TLayout {
    let mut l = TLayout {
        close: Rect::new(TW - 40.0, 4.0, 30.0, 28.0),
        ..Default::default()
    };
    match kind {
        // 通知没有动作按钮，看一眼就完了
        3 => {}
        // 图片：按真实长宽比居中放，下面「查看」「保存」，按钮跟别的弹窗一样靠右
        4 => {
            l.pic = Rect::new((TW - pic.0) / 2.0, 28.0, pic.0, pic.1);
            let bw = 100.0;
            let b2x = TW - 14.0 - bw;
            l.b1 = Rect::new(b2x - 8.0 - bw, th - 42.0, bw, 32.0);
            l.b2 = Rect::new(b2x, th - 42.0, bw, 32.0);
        }
        // 链接 / 验证码只有右边一个按钮
        _ => {
            l.b1 = Rect::new(TW - 16.0 - 84.0, (th - 32.0) / 2.0, 84.0, 32.0);
        }
    }
    l
}

/// 手机大多是竖图，预览框跟着图的长宽比走：宽最多 372，高最多 300
fn fit_preview(path: &str) -> (f32, f32) {
    let (iw, ih) = crate::gfx::image_size(path).unwrap_or((4.0, 3.0));
    let s = (372.0 / iw).min(300.0 / ih);
    ((iw * s).round(), (ih * s).round())
}

/// 手机推过来一条东西时弹的小窗。链接 / 验证码 / 通知 / 图片共用这一套，
/// 差别只在标题、正文和右边那个按钮（打开还是复制）
struct RelayToast {
    app: *mut App,
    /// 0 链接 / 2 验证码 / 3 通知 / 4 图片
    kind: u8,
    title: String,
    body: String,
    /// 网址 / 验证码 / 图片路径
    payload: String,
    th: f32,
    /// 图片预览的宽高（按原图比例算好的）
    pic: (f32, f32),
    dpi: u32,
    canvas: Option<Canvas>,
    hover: u8,
    /// 已经显示了多少秒，鼠标停在小窗上就清零
    secs: u32,
}

fn toast_draw(t: &mut RelayToast, c: &mut Canvas) {
    let l = t_layout(t.th, t.kind, t.pic);
    c.fill(0.0, 0.0, TW, t.th, C_WHITE);
    c.left(&t.title, 18.0, 6.0, TW - 100.0, 18.0, 10.5, false, C_MUTE);

    let close = |c: &mut Canvas, hover: u8| {
        if hover == LT_CLOSE {
            c.round(l.close.x, l.close.y, l.close.w, l.close.h, 6.0, C_HOVER);
        }
        let xc = l.close.x + 15.0;
        let yc = l.close.y + 14.0;
        let col = if hover == LT_CLOSE { C_TEXT } else { C_MUTE };
        c.line(xc - 4.5, yc - 4.5, xc + 4.5, yc + 4.5, col, 1.3);
        c.line(xc + 4.5, yc - 4.5, xc - 4.5, yc + 4.5, col, 1.3);
    };

    if t.kind == 4 {
        // 图在上面，看得见就不需要文件名；不写名字，点图即查看
        if !c.image(&t.payload, l.pic.x, l.pic.y, l.pic.w, l.pic.h) {
            c.round(l.pic.x, l.pic.y, l.pic.w, l.pic.h, 8.0, C_SOFT);
            c.center("图片", l.pic.x, l.pic.y, l.pic.w, l.pic.h, 13.0, false, C_MUTE);
        }
        c.round_line(
            l.pic.x + 0.5,
            l.pic.y + 0.5,
            l.pic.w - 1.0,
            l.pic.h - 1.0,
            4.0,
            C_LINE,
            1.0,
        );
        close(c, t.hover);
        btn_primary(c, l.b1, "查看", true, t.hover == LT_OPEN);
        btn_ghost(c, l.b2, "保存", t.hover == LT_SAVE, false);
        return;
    }

    close(c, t.hover);

    let body_h = t.th - 34.0 - 14.0;
    let right = if t.kind == 0 || t.kind == 2 { 92.0 } else { 0.0 };
    c.text(
        &t.body,
        18.0,
        34.0,
        TW - 18.0 - 18.0 - right,
        body_h,
        11.5,
        t.kind != 3,
        C_TEXT,
        AL_LEFT,
        VA_TOP,
        true,
        true,
    );
    match t.kind {
        3 => {}
        2 => btn_primary(c, l.b1, "复制", true, t.hover == LT_OPEN),
        _ => btn_primary(c, l.b1, "打开", true, t.hover == LT_OPEN),
    }
}

unsafe fn toast_paint(hwnd: HWND) {
    let mut ps = std::mem::zeroed::<PAINTSTRUCT>();
    let _hdc = BeginPaint(hwnd, &mut ps);
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut RelayToast;
    if !ptr.is_null() {
        let t = &mut *ptr;
        let (pw, ph) = client_px(hwnd);
        let dpi = t.dpi as f32;
        let mut cv = t.canvas.take();
        if cv.is_none() {
            cv = Canvas::new(hwnd as isize, dpi, pw, ph);
        }
        if let Some(c) = cv.as_mut() {
            c.resize(pw, ph);
            if c.begin(C_WHITE) {
                toast_draw(t, c);
                c.end();
            }
        }
        t.canvas = cv;
    }
    EndPaint(hwnd, &ps);
}

/// 右下角贴着工作区放，不挡任务栏
unsafe fn place_toast(hwnd: HWND, dpi: u32, th: f32) {
    let scale = dpi as f32 / 96.0;
    let w = (TW * scale).round() as i32;
    let h = (th * scale).round() as i32;
    let mut wa = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut wa as *mut RECT as *mut core::ffi::c_void, 0);
    let m = (24.0 * scale).round() as i32;
    SetWindowPos(
        hwnd,
        std::ptr::null_mut(),
        wa.right - w - m,
        wa.bottom - h - m,
        w,
        h,
        SWP_NOZORDER | SWP_NOACTIVATE,
    );
    let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, (14.0 * scale) as i32, (14.0 * scale) as i32);
    if !rgn.is_null() {
        SetWindowRgn(hwnd, rgn, 1);
    }
}

unsafe extern "system" fn toast_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut RelayToast;
    match msg {
        WM_CREATE => {
            let cs = &*(lp as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            let t = &mut *(cs.lpCreateParams as *mut RelayToast);
            // 建窗时 GetDpiForWindow 常常还报 96，别把外面算好的 DPI 覆盖掉
            if t.dpi == 0 {
                let dpi = GetDpiForWindow(hwnd);
                t.dpi = if dpi == 0 { 96 } else { dpi };
            }
            SetTimer(hwnd, 1, 1000, None);
            0
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            toast_paint(hwnd);
            0
        }
        WM_MOUSEMOVE => {
            if !ptr.is_null() {
                let t = &mut *ptr;
                let (pw, _ph) = client_px(hwnd);
                let scale = pw as f32 / TW;
                let x = (lp & 0xffff) as i16 as i32 as f32 / scale;
                let y = ((lp >> 16) & 0xffff) as i16 as i32 as f32 / scale;
                let l = t_layout(t.th, t.kind, t.pic);
                let hv = if l.close.has(x, y) {
                    LT_CLOSE
                } else if l.b1.has(x, y) {
                    LT_OPEN
                } else if l.b2.has(x, y) {
                    LT_SAVE
                } else if t.kind == 4 && l.pic.has(x, y) {
                    0
                } else {
                    0
                };
                if hv != t.hover {
                    t.hover = hv;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            0
        }
        WM_LBUTTONDOWN => {
            if ptr.is_null() {
                return 0;
            }
            let t = &mut *ptr;
            let (pw, _ph) = client_px(hwnd);
            let scale = pw as f32 / TW;
            let x = (lp & 0xffff) as i16 as i32 as f32 / scale;
            let y = ((lp >> 16) & 0xffff) as i16 as i32 as f32 / scale;
            let l = t_layout(t.th, t.kind, t.pic);
            let hit = if l.close.has(x, y) {
                LT_CLOSE
            } else if l.b1.has(x, y) {
                LT_OPEN
            } else if l.b2.has(x, y) {
                LT_SAVE
            } else if t.kind == 4 && l.pic.has(x, y) {
                // 点图也是查看
                LT_OPEN
            } else {
                0
            };
            let kind = t.kind;
            let payload = t.payload.clone();
            let app = t.app;
            match hit {
                LT_CLOSE => {
                    DestroyWindow(hwnd);
                }
                LT_OPEN if kind == 4 => {
                    // 查看：交给系统的看图程序打开，图片仍在缓存里。
                    // 打成不打开是用户自己点的，成功不必再报一句，只有失败才说话
                    let ok = engine::open_file(&payload);
                    if !app.is_null() && !ok {
                        set_tip(&*app, "没能打开这张图".to_string());
                        InvalidateRect((*app).hwnd, std::ptr::null(), 0);
                    }
                    DestroyWindow(hwnd);
                }
                LT_SAVE if kind == 4 => {
                    // 保存 = 另存为：让用户自己挑放哪儿。存到哪儿在系统对话框里已经看得见，不再重复报
                    let r = save_pic_as(hwnd, &payload);
                    if !app.is_null() {
                        match &r {
                            Some(_) => {
                                DestroyWindow(hwnd);
                            }
                            None => {
                                // 用户取消：小窗留着，还能再点查看
                                t.hover = 0;
                                InvalidateRect(hwnd, std::ptr::null(), 0);
                            }
                        }
                    } else if r.is_some() {
                        DestroyWindow(hwnd);
                    }
                }
                LT_OPEN => {
                    let (ok, _done) = if kind == 2 {
                        (
                            engine::copy_text(&(*app).sh, &payload),
                            "验证码已复制到剪贴板".to_string(),
                        )
                    } else {
                        (engine::open_link(&payload), "已打开手机发来的链接".to_string())
                    };
                    // 用剪贴板了、用浏览器打开了，都是用户自己的动作，成功不报，失败才报
                    if !app.is_null() && !ok {
                        set_tip(&*app, "这一步没能完成".to_string());
                        InvalidateRect((*app).hwnd, std::ptr::null(), 0);
                    }
                    DestroyWindow(hwnd);
                }
                _ => {}
            }
            0
        }
        WM_TIMER => {
            if !ptr.is_null() {
                let t = &mut *ptr;
                // 鼠标停在这条通知上就不计时，免得正要点就被收走
                let mut p = POINT { x: 0, y: 0 };
                GetCursorPos(&mut p);
                let mut wr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                GetWindowRect(hwnd, &mut wr);
                let inside = p.x >= wr.left && p.x <= wr.right && p.y >= wr.top && p.y <= wr.bottom;
                if inside {
                    t.secs = 0;
                } else {
                    t.secs += 1;
                    if t.secs >= 20 {
                        DestroyWindow(hwnd);
                    }
                }
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            if !ptr.is_null() {
                let app = (*ptr).app;
                if !app.is_null() {
                    let mut slot = (*app).link_toast.lock().unwrap();
                    if *slot == hwnd {
                        *slot = std::ptr::null_mut();
                    }
                }
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// 小窗高度：链接和验证码一行正文就够，通知两三行，图片按预览图的比例如实算
fn toast_h(kind: u8, pic: (f32, f32)) -> f32 {
    match kind {
        3 => 104.0,
        // 头 28 + 图 + 间隔 12 + 按钮 32 + 底 10
        4 => 82.0 + pic.1.max(80.0),
        _ => 84.0,
    }
}

unsafe fn show_relay_toast(app_ptr: *mut App, r: engine::Relay) {
    if app_ptr.is_null() {
        return;
    }
    let app = &*app_ptr;
    // 已经有一条在显示：换成新的这条，重新计时，不叠窗
    let cur = *app.link_toast.lock().unwrap();
    let pic = if r.kind == 4 { fit_preview(&r.payload) } else { (0.0, 0.0) };
    let th = toast_h(r.kind, pic);
    if !cur.is_null() && IsWindow(cur) != 0 {
        let p = GetWindowLongPtrW(cur, GWLP_USERDATA) as *mut RelayToast;
        if !p.is_null() {
            (*p).kind = r.kind;
            (*p).title = r.title;
            (*p).body = r.body;
            (*p).payload = r.payload;
            (*p).th = th;
            (*p).pic = pic;
            (*p).secs = 0;
            place_toast(cur, (*p).dpi, th);
            InvalidateRect(cur, std::ptr::null(), 0);
            ShowWindow(cur, SW_SHOWNOACTIVATE);
            return;
        }
    }

    let hinst = GetModuleHandleW(std::ptr::null());
    let cls = wide("VdropToast");
    let mut wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW | CS_DROPSHADOW,
        lpfnWndProc: Some(toast_proc),
        hInstance: hinst,
        hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
        hbrBackground: std::ptr::null_mut(),
        lpszClassName: cls.as_ptr(),
        ..std::mem::zeroed()
    };
    RegisterClassW(&mut wc);

    // DPI 直接用主窗算好的那个：弹窗刚建出来时 GetDpiForWindow 还会报 96，
    // 那样后面按坐标命中就全错位
    let dpi = if app.dpi == 0 { 96 } else { app.dpi };
    let title_w: Vec<u16> = format!("{}\0", r.title).encode_utf16().collect();
    let boxed = Box::new(RelayToast {
        app: app_ptr,
        kind: r.kind,
        title: r.title,
        body: r.body,
        payload: r.payload,
        th,
        pic,
        dpi,
        canvas: None,
        hover: 0,
        secs: 0,
    });
    let t = Box::into_raw(boxed);
    let scale = dpi as f32 / 96.0;
    // 不挂主窗做 owner：主窗收到托盘里时，被拥有的窗口会跟着一起隐藏，通知就弹不出来了
    let hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
        cls.as_ptr(),
        title_w.as_ptr(),
        WS_POPUP,
        0,
        0,
        (TW * scale).round() as i32,
        (th * scale).round() as i32,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        hinst,
        t as *const core::ffi::c_void,
    );
    if hwnd.is_null() {
        drop(Box::from_raw(t));
        return;
    }
    *app.link_toast.lock().unwrap() = hwnd;
    place_toast(hwnd, dpi, th);
    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    UpdateWindow(hwnd);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let app_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut App;

    match msg {
        WM_NCCALCSIZE => {
            // 去掉系统标题栏，客户区铺满整个窗口
            if wp != 0 {
                return 0;
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_GETMINMAXINFO => {
            // 拖边改大小可以，但别缩到布局放不下：最小就是默认的 972×708，
            // 字号调大时侧栏跟着加宽，最小值也一起长
            let mmi = &mut *(lp as *mut MINMAXINFO);
            let (scale, fsc) = if app_ptr.is_null() {
                (1.0, 1.0)
            } else {
                let a = &*app_ptr;
                let f = a.sh.cfg.lock().map(|g| g.font).unwrap_or(engine::FONT_DEFAULT);
                (a.dpi as f32 / 96.0, (f / engine::FONT_BASE).max(0.5))
            };
            mmi.ptMinTrackSize.x = ((LOG_W + (fsc - 1.0) * 200.0) * scale).round() as i32;
            mmi.ptMinTrackSize.y = ((LOG_H + (fsc - 1.0) * 90.0) * scale).round() as i32;
            0
        }
        WM_NCHITTEST => {
            let x = (lp & 0xffff) as i16 as i32;
            let y = ((lp >> 16) & 0xffff) as i16 as i32;
            let mut pt = POINT { x, y };
            ScreenToClient(hwnd, &mut pt);
            let dpi = if app_ptr.is_null() { 96 } else { (*app_ptr).dpi };
            let scale = dpi as f32 / 96.0;
            let dx = pt.x as f32 / scale;
            let dy = pt.y as f32 / scale;
            let (cwp, chp) = client_px(hwnd);
            let (w_, h_) = (cwp as f32 / scale, chp as f32 / scale);
            let b = 5.0;
            let (left, right, up, down) = (dx < b, dx > w_ - b, dy < b, dy > h_ - b);
            // 四条边和四个角交给系统拖大小
            match (left, right, up, down) {
                (true, _, true, _) => return HTTOPLEFT as LRESULT,
                (_, true, true, _) => return HTTOPRIGHT as LRESULT,
                (true, _, _, true) => return HTBOTTOMLEFT as LRESULT,
                (_, true, _, true) => return HTBOTTOMRIGHT as LRESULT,
                (true, _, _, _) => return HTLEFT as LRESULT,
                (_, true, _, _) => return HTRIGHT as LRESULT,
                (_, _, true, _) => return HTTOP as LRESULT,
                (_, _, _, true) => return HTBOTTOM as LRESULT,
                _ => {}
            }
            if dy < TITLE_H && dx < w_ - 92.0 {
                return HTCAPTION as LRESULT;
            }
            HTCLIENT as LRESULT
        }
        WM_CREATE => {
            let dpi = GetDpiForWindow(hwnd);
            let app = Box::new(App {
                sh: engine::Shared::new(),
                hwnd,
                dpi: if dpi == 0 { 96 } else { dpi },
                canvas: None,
                page: Mutex::new(0),
        login_tab: Mutex::new(0),
                hover: Mutex::new(H_NONE),
                dlg: Mutex::new(std::ptr::null_mut()),
                pick: Mutex::new(std::ptr::null_mut()),
                hit: Mutex::new(Hits::default()),
                link_toast: Mutex::new(std::ptr::null_mut()),
                bar_seen: Mutex::new(String::new()),
                rows: Mutex::new(Vec::new()),
                recv_dir: PathBuf::new(),
                hist_scroll: Mutex::new(0.0),
                hist_map: Mutex::new([0usize; 10]),
                hist_pic: Mutex::new([false; 10]),
                set_sub: Mutex::new(0),
                last: Mutex::new((255, String::new(), 0, 0, 0, 0)),
                tt: Mutex::new((0, 0.0, 0.0, 0, false)),
                confirm: Mutex::new(false),
                confirm_rows: Mutex::new(false),
                acct_menu: Mutex::new(false),
                diag: Mutex::new(Vec::new()),
                set_scroll: Mutex::new(0.0),
                set_limit: Mutex::new(0.0),
                // 启动这一刻就先看一次：本来就没网的话，后面网连上时才算「断开→连通」
                net_seen: Mutex::new(engine::net_up()),
                net_tick: Mutex::new(0),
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
            app.recv_dir = if custom.trim().is_empty() { dir.join("接收") } else { PathBuf::from(custom) };
            let _ = std::fs::create_dir_all(&app.recv_dir);

            add_tray(hwnd);
            DragAcceptFiles(hwnd, 1);
            SetTimer(hwnd, 1, 100, None);
            // 没网就不去敲手机：不出码、也不扫。等网连上，定时器那边补扫一次
            let net = engine::net_up();
            let resumed = if net { app.sh.resume() } else { None };
            if let Some(ref name) = resumed {
                // 上次连过的设备：启动直接静默连回去，连不上再出码
                app.sh.set_state(1, &format!("正在连接 {name}…"));
            }
            engine::spawn(Arc::clone(&app.sh));
            // 没登录过账号：启动直接停在登录页，先选「登录账号，自动连接」
            // 还是「暂不登录，手动连接」，跟官方第一步一致
            if app.sh.cfg.lock().unwrap().account_token.is_empty() {
                *app.page.lock().unwrap() = 3;
            } else {
                // 已登录：有网就在局域网里认一遍同账号设备（只探 10191，不调官方接口），
                // 认到就自动连上。启动时还没记过设备、或正在连上次那台，就别同时再扫一遍
                if !net {
                    engine::say(
                        &app.sh,
                        "网络未连接 · 连上 Wi-Fi 后会自动找回设备",
                        1,
                    );
                } else if resumed.is_none() {
                    engine::scan_lan(Arc::clone(&app.sh));
                }
                // 上次登录拿到的头像地址：本地没有这张图就补一次（URL 没变不会重复下）
                let av = app.sh.cfg.lock().unwrap().account_avatar.clone();
                engine::spawn_avatar(Arc::clone(&app.sh), av);
            }
            // 启动后不主动找你、也不主动调官方接口：二维码等用户点了才申请，
            // 避免无谓的接口调用被限流
            0
        }
        WM_DPICHANGED => {
            if !app_ptr.is_null() {
                let app = &mut *app_ptr;
                let dpi = (wp & 0xffff) as u32;
                app.dpi = if dpi == 0 { 96 } else { dpi };
                if let Some(c) = app.canvas.as_mut() {
                    c.set_dpi(app.dpi as f32);
                }
                resize_main_window(hwnd, app.dpi);
                let target = &*(lp as *const RECT);
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    target.left,
                    target.top,
                    (LOG_W * app.dpi as f32 / 96.0).round() as i32,
                    (LOG_H * app.dpi as f32 / 96.0).round() as i32,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_SIZE => {
            if !app_ptr.is_null() {
                let app = &mut *app_ptr;
                if let Some(c) = app.canvas.as_mut() {
                    let (pw, ph) = client_px(hwnd);
                    c.resize(pw, ph);
                }
            }
            0
        }
        WM_PAINT => {
            if !app_ptr.is_null() {
                paint_main(&mut *app_ptr);
            }
            0
        }
        WM_ERASEBKGND => 1,
        WM_TIMER => {
            if !app_ptr.is_null() {
                let app = &mut *app_ptr;
                // 1) 状态栏那句话变了就重画。内容在 engine::Shared.bar 里，
                //    这里只记上一次画出去的文本，不做搬运、不排队
                let bar_now = app.sh.bar.lock().map(|g| format!("{}|{}", g.1, g.0)).unwrap_or_default();
                {
                    let mut seen = app.bar_seen.lock().unwrap();
                    if *seen != bar_now {
                        *seen = bar_now;
                        drop(seen);
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                }
                // 引擎要求重画（比如刚扫完局域网）
                if app.sh.dirty.swap(false, Ordering::Relaxed) {
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                // 3) 每 2 秒一次：看网络状态，再让引擎自己判断要不要去自动连接。
                //    局域网探路不用像官方接口那样卡频率（那不是会封号的东西），
                //    但全段 /24 扫仍按本机网络开销节流，具体节奏在 engine::auto_tick 里。
                //    没登录过账号、没网、已连接时它自己就什么都不做——不连、也不扫
                {
                    let mut tick = app.net_tick.lock().unwrap();
                    *tick = (*tick).wrapping_add(1);
                    let check = *tick % 20 == 0;
                    drop(tick);
                    if check {
                        let up = engine::net_up();
                        let prev = {
                            let mut s = app.net_seen.lock().unwrap();
                            let p = *s;
                            *s = up;
                            p
                        };
                        // 只在网络状态真的翻了的时候说一句，平时不吵
                        if up != prev {
                            engine::say(
                                &app.sh,
                                if up {
                                    "网络已恢复 · 正在自动找回设备"
                                } else {
                                    "网络未连接 · 先连上 Wi-Fi 或热点"
                                },
                                1,
                            );
                        }
                        if up {
                            engine::auto_tick(Arc::clone(&app.sh));
                        }
                    }
                }
                // 手机发过来的文件补进「最近传输」那一栏，状态是「已接收」。
                // 只在文件传输页有这一栏，但 rows 是先存着，切过去也能看到
                {
                    let got: Vec<(String, u64, String)> = app
                        .sh
                        .recv_rows
                        .lock()
                        .map(|mut v| std::mem::take(&mut *v))
                        .unwrap_or_default();
                    if !got.is_empty() {
                        let mut rows = app.rows.lock().unwrap();
                        for (name, size, path) in got {
                            rows.insert(
                                0,
                                Row { name, size, status: 3, time: now_stamp(), path },
                            );
                        }
                        rows.truncate(20);
                        drop(rows);
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                }
                // 2) 连接状态不写状态栏：左侧设备卡的副标题（正在连接…/扫码后连接/IP）和
                //    那个小圆点一直在显示它，状态栏只负责「一次性的一件事」
                //    那句话一直挂着，直到下一条把它盖掉——不按时间自己消失
                // 手机推来一条东西：链接 / 验证码 / 通知 / 图片都走这条，弹小窗由用户决定
                let popup = app.sh.popup.lock().unwrap().take();
                if let Some(r) = popup {
                    // 通知接力是真正的「通知」，交给系统通知平台，别自己画窗
                    if r.kind == 3 {
                        if !notify::enabled() {
                            // 系统里这一项被关了，系统会直接丢弃，得让用户知道去哪开
                            set_tip(app, "vdrop 的通知在系统里被关掉了，去「设置 → 通知」打开".into());
                            InvalidateRect(hwnd, std::ptr::null(), 0);
                            engine::log("[noti] 系统里 vdrop 的通知是关的，这条没发");
                        } else {
                            // 带手机那张图发；图那条路走不通就退回只有文字的那条
                            let mut ok = notify::toast_icon(&r.title, &r.body, &r.icon);
                            if !ok && !r.icon.is_empty() {
                                engine::log("[noti] 带图的通知没发出去，退回不带图");
                                ok = notify::toast(&r.title, &r.body);
                            }
                            if !ok {
                                set_tip(app, "这条通知没能发出去".into());
                                InvalidateRect(hwnd, std::ptr::null(), 0);
                                engine::log("[noti] 系统通知没发出去");
                            }
                        }
                    } else if r.kind == 4 && !r.payload.is_empty() {
                        // 官方是收到就进剪贴板，不用再点一下；右下角那条图片小窗已经告诉用户收到了，
                        // 状态栏不再重复说一句
                        engine::copy_image(&r.payload);
                        show_relay_toast(app_ptr, r);
                    } else {
                        show_relay_toast(app_ptr, r);
                    }
                }
                // 鼠标离开时收不到移动消息，定时兜底：刷新悬停高亮，并在光标真的出窗口后收起气泡
                let mut p = POINT { x: 0, y: 0 };
                GetCursorPos(&mut p);
                let mut cr = POINT { x: p.x, y: p.y };
                ScreenToClient(hwnd, &mut cr);
                // 消息是客户区物理像素，绘制是 DIP，除掉缩放才对得上
                let k = (app.dpi as f32 / 96.0).max(0.5);
                let (cwp, chp) = client_px(hwnd);
                let (dx, dy) = (cr.x as f32 / k, cr.y as f32 / k);
                let inside = dx >= 0.0
                    && dy >= 0.0
                    && dx <= cwp as f32 / k
                    && dy <= chp as f32 / k;
                let want = if inside { app.hit.lock().unwrap().id(dx, dy) } else { H_NONE };
                let mut repaint = false;
                {
                    let mut h = app.hover.lock().unwrap();
                    if *h != want {
                        *h = want;
                        repaint = true;
                    }
                }
                // 呼出由移动消息负责，这里只管「停够 0.15 秒」和「光标已经离开」两件事
                {
                    let mut tt = app.tt.lock().unwrap();
                    if !inside && tt.4 {
                        *tt = (0, 0.0, 0.0, now_ms(), false);
                        repaint = true;
                    } else if tt.0 > 0 && !tt.4 && now_ms().saturating_sub(tt.3) >= 150 {
                        tt.4 = true;
                        repaint = true;
                    }
                }
                if repaint {
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }

                let (phase, msg, qr_n, dev) = {
                    let g = app.sh.st.lock().unwrap();
                    (g.phase, g.msg.clone(), g.qr.as_ref().map(|q| q.n).unwrap_or(0), app.sh.phone_name.lock().unwrap().clone())
                };
                let stamp = format!("{msg}|{dev}");
                let tip_len = app.sh.bar.lock().map(|g| g.0.len()).unwrap_or(0);
                let page = *app.page.lock().unwrap() as usize;
                let hist_n = app.sh.hist.lock().map(|h| h.len()).unwrap_or(0);
                let mut last = app.last.lock().unwrap();
                if last.0 != phase
                    || last.1 != stamp
                    || last.2 != qr_n
                    || last.3 != tip_len
                    || last.4 != page
                    || last.5 != hist_n
                {
                    // 来新记录了就跳回最新一条，别让人停在旧位置
                    if last.5 != hist_n {
                        *app.hist_scroll.lock().unwrap() = 0.0;
                    }
                    *last = (phase, stamp, qr_n, tip_len, page, hist_n);
                    drop(last);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            0
        }
        WM_MOUSEMOVE => {
            if app_ptr.is_null() {
                return 0;
            }
            let app = &mut *app_ptr;
            // 消息里的坐标是客户区物理像素，绘制用 DIP，先除掉缩放再命中
            let k = (app.dpi as f32 / 96.0).max(0.5);
            let dx = (lp & 0xffff) as i16 as i32 as f32 / k;
            let dy = ((lp >> 16) & 0xffff) as i16 as i32 as f32 / k;
            let mut repaint = false;
            let want = app.hit.lock().map(|h| h.id(dx, dy)).unwrap_or(H_NONE);
            {
                let mut hv = app.hover.lock().unwrap();
                if *hv != want {
                    *hv = want;
                    repaint = true;
                }
            }
            // 接力列表：停在哪一行记下来，计时交给定时器
            let (mut row, mut ry, mut rh) = (0usize, 0.0f32, 0.0f32);
            if *app.page.lock().unwrap() == 2 {
                if let Ok(hs) = app.hit.lock() {
                    for (i, r) in hs.hist_row.iter().enumerate() {
                        if r.w > 0.0 && r.has(dx, dy) {
                            row = i + 1;
                            ry = r.y;
                            rh = r.h;
                            break;
                        }
                    }
                }
            }
            {
                let mut tt = app.tt.lock().unwrap();
                // 只有两种行会出气泡：内容被截断的文字行、图片行。
                // 文字完整显示的普通行，鼠标划过什么也不弹
                let (clip, pic, in_body) = {
                    let hs = *app.hit.lock().unwrap();
                    let vi = row.saturating_sub(1);
                    (
                        hs.hist_clip.get(vi).copied().unwrap_or(false),
                        app.hist_pic.lock().map(|p| p[vi.min(9)]).unwrap_or(false),
                        hs.hist_body.get(vi).map(|b| b.has(dx, dy)).unwrap_or(false),
                    )
                };
                let want_row = if row > 0 && in_body && (clip || pic) {
                    row
                } else {
                    0
                };
                if tt.0 != want_row {
                    *tt = (
                        want_row,
                        if want_row > 0 { ry } else { 0.0 },
                        if want_row > 0 { rh } else { 0.0 },
                        now_ms(),
                        false,
                    );
                    repaint = true;
                }
            }
            if repaint {
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_MOUSEWHEEL => {
            if app_ptr.is_null() {
                return 0;
            }
            let app = &*app_ptr;
            let page = *app.page.lock().unwrap();
            // 设置页的设备互联比窗口高，底下那张诊断要能滚到
            if page == 1 {
                if *app.set_sub.lock().unwrap() != 1 {
                    return 0;
                }
                let delta = ((wp >> 16) & 0xffff) as i16 as i32;
                let notches = delta as f32 / 120.0;
                let mut lines: u32 = 3;
                unsafe {
                    SystemParametersInfoW(
                        SPI_GETWHEELSCROLLLINES,
                        0,
                        &mut lines as *mut u32 as *mut core::ffi::c_void,
                        0,
                    );
                }
                let step = 22.0 * (lines.clamp(1, 20)) as f32;
                let limit = *app.set_limit.lock().unwrap();
                let mut sc = app.set_scroll.lock().unwrap();
                *sc = (*sc - notches * step).clamp(0.0, limit);
                drop(sc);
                InvalidateRect(hwnd, std::ptr::null(), 0);
                return 0;
            }
            if page != 2 {
                return 0;
            }
            let delta = ((wp >> 16) & 0xffff) as i16 as i32;
            let notches = delta as f32 / 120.0;
            // 一格滚多远跟系统设置走（设置 → 鼠标 → 每次要滚动的行数），不自己定
            let mut lines: u32 = 3;
            unsafe {
                SystemParametersInfoW(
                    SPI_GETWHEELSCROLLLINES,
                    0,
                    &mut lines as *mut u32 as *mut core::ffi::c_void,
                    0,
                );
            }
            let fsc = app
                .sh
                .cfg
                .lock()
                .map(|g| (g.font / engine::FONT_BASE).max(0.5))
                .unwrap_or(1.0);
            let step = if lines == 0 {
                // 系统设成「不滚动」
                0.0
            } else if lines == u32::MAX {
                // 系统设成「整页」：一页就是列表能露出的高度
                let (_, ph) = unsafe { client_px(app.hwnd) };
                let k = (app.dpi as f32 / 96.0).max(0.5);
                (ph as f32 / k - TITLE_H - BAR_H - FOOT_BAR_H).max(0.0)
            } else {
                // 一行就是列表里一行文字的高度
                38.0 * fsc * lines as f32
            };
            let mut sc = app.hist_scroll.lock().unwrap();
            *sc = (*sc - notches * step).max(0.0);
            drop(sc);
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_LBUTTONDOWN => {
            if app_ptr.is_null() {
                return 0;
            }
            let app = &mut *app_ptr;
            // 消息坐标是客户区物理像素，点位是 DIP，按 DPI 折算
            let k = (app.dpi as f32 / 96.0).max(0.5);
            let dx = (lp & 0xffff) as i16 as i32 as f32 / k;
            let dy = ((lp >> 16) & 0xffff) as i16 as i32 as f32 / k;
            let hits = *app.hit.lock().unwrap();
            let hits_id = hits.id(dx, dy);
            // 确认框开着的时候，点别处一律不算，只认它自己的两个按钮
            if *app.confirm.lock().unwrap() && hits_id != H_CFM_OK && hits_id != H_CFM_NO {
                return 0;
            }
            // 账号菜单开着时，点到菜单和账号卡以外的地方就先收起来（这次点击照常生效）
            if *app.acct_menu.lock().unwrap()
                && hits_id != H_LOGOUT
                && hits_id != H_LOGOUT_PAGE
                && hits_id != H_ACCOUNT
            {
                *app.acct_menu.lock().unwrap() = false;
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            match hits_id {
                H_CLOSE => {
                    ShowWindow(hwnd, SW_HIDE);
                }
                H_MIN => {
                    ShowWindow(hwnd, SW_MINIMIZE);
                }
                H_DISC => {
                    {
                        let mut g = app.sh.st.lock().unwrap();
                        g.msg = "正在断开…".into();
                    }
                    // 这是用户自己的意思：在他手动点连接/扫码之前，自动连接不许把他拉回来
                    app.sh.user_off.store(true, Ordering::Relaxed);
                    app.sh.want_drop.store(true, Ordering::Relaxed);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                H_NAV_T => {
                    *app.page.lock().unwrap() = 0;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                H_NAV_S => {
                    *app.page.lock().unwrap() = 1;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                H_NAV_R => {
                    *app.page.lock().unwrap() = 2;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                H_NAV_C => {
                    // 侧栏「连接设备」：回到三选一页；已登录默认停在账号那一栏
                    *app.page.lock().unwrap() = 3;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                H_PRIMARY => {
                    if app.sh.st.lock().unwrap().phase == 2 {
                        let files = pick_files(hwnd);
                        do_send(app_ptr, files);
                    }
                }
                H_GHOST => open_recv_dir(app),
                H_LOGIN_ACC => {
                start_login(app.sh.clone(), hwnd);
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            H_TAB0 | H_TAB1 | H_TAB2 => {
                // 三种方式互斥切换，切过去不自作主张出码
                let t = hits_id - H_TAB0;
                *app.login_tab.lock().unwrap() = t;
                // 切 tab 不自动扫：列表只在启动、登录成功、网络恢复、以及用户点
                // 「刷新设备列表」时刷新
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            H_LQR => {
                // 连接设备页：只有点这个按钮才去申请账号二维码
                start_login(app.sh.clone(), hwnd);
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            H_LOGIN_MAN => {
                // 暂不登录：回文件传输页，并当场申请一张手动连接用的二维码
                {
                    let mut p = app.page.lock().unwrap();
                    *p = 0;
                }
                if let Ok(mut g) = LOGIN.lock() {
                    g.state = 0;
                }
                app.sh.want_pair.store(true, Ordering::Relaxed);
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            H_LOGIN_QR => {
                // 失效的码被点了一下：重新申请，state 归到「申请中」由线程接管
                start_login(app.sh.clone(), hwnd);
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            H_ACCOUNT => {
                if !app.sh.cfg.lock().unwrap().account_token.is_empty() {
                    // 已登录：点卡片是开/关「退出登录」菜单，不再跳登录页
                    let mut m = app.acct_menu.lock().unwrap();
                    *m = !*m;
                } else {
                    // 没登录：进「连接设备 → 登录账号」
                    *app.page.lock().unwrap() = 3;
                    *app.login_tab.lock().unwrap() = 0;
                    if let Ok(mut g) = LOGIN.lock() {
                        g.state = 0;
                    }
                }
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            H_LOGOUT | H_LOGOUT_PAGE => {
                // 退出登录：令牌、昵称、头像地址一起清掉，头像缓存也删，
                // 下次换账号不会贴错图。设备保持现状，用户要断自己点「断开」
                {
                    let mut g = app.sh.cfg.lock().unwrap();
                    g.account_token.clear();
                    g.account_open_id.clear();
                    g.account_name.clear();
                    g.account_avatar.clear();
                    g.save();
                }
                engine::clear_avatar();
                engine::log("[account] 已退出登录");
                engine::clear_account_devices(Arc::clone(&app.sh));
                *app.acct_menu.lock().unwrap() = false;
                {
                    let mut g = app.sh.st.lock().unwrap();
                    g.msg = "已退出登录".into();
                }
                if let Ok(mut g) = LOGIN.lock() {
                    g.state = 0;
                    g.scan.clear();
                    g.nick.clear();
                    g.err.clear();
                }
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            H_LOGIN_BACK => {
                {
                    let mut p = app.page.lock().unwrap();
                    *p = 0;
                }
                // 退出登录页同时把状态归零，下次进来还是那两个按钮
                if let Ok(mut g) = LOGIN.lock() {
                    g.state = 0;
                }
                if let Ok(mut g) = LOGIN.lock() {
                    g.state = 0;
                }
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            H_DEVICE => {
                // 已连接时这张卡是「点开看设备信息」；没连上时它就是入口，点了去连接设备页
                let connected = app.sh.st.lock().map(|g| g.phase == 2).unwrap_or(false);
                if !connected {
                    *app.page.lock().unwrap() = 3;
                    *app.login_tab.lock().unwrap() = 0;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            H_QR => {
                    {
                        let mut g = app.sh.st.lock().unwrap();
                        g.phase = 1;
                        g.msg = "正在申请二维码…".into();
                    }
                    // 扫码是扫码配对新目标，跟「本次启动不再自动连接」不冲突：那个标志只管自动重连
                    app.sh.want_pair.store(true, Ordering::Relaxed);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                H_RESUME => {
                    // 未连接页的「去连接设备」：进三选一页
                    *app.page.lock().unwrap() = 3;
                    *app.login_tab.lock().unwrap() = 0;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                H_CHG0 => open_name_dialog(app_ptr),
                H_CHG1 => open_picker(app_ptr, PickMode::Local),
                H_CHG2 => open_picker(app_ptr, PickMode::Phone),
                H_SUB0 | H_SUB1 | H_SUB2 | H_SUB3 | H_SUB4 | H_SUB5 => {
                    *app.set_sub.lock().unwrap() = match hits_id {
                        H_SUB0 => 0,
                        H_SUB1 => 1,
                        H_SUB2 => 2,
                        H_SUB3 => 3,
                        H_SUB4 => 4,
                        _ => 5,
                    };
                    // 换页从顶上开始看
                    *app.set_scroll.lock().unwrap() = 0.0;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                H_CONN0 | H_CONN1 | H_CONN2 | H_CONN3 => {
                    let idx = (hits_id - H_CONN0) as usize;
                    let page_now = *app.page.lock().unwrap();
                    let tab = *app.login_tab.lock().unwrap();
                    let ip = if page_now == 3 && tab == 2 {
                        // 局域网搜索：列表是全量的，可能不是本账号
                        app.sh
                            .all_devs
                            .lock()
                            .ok()
                            .and_then(|d| d.get(idx).map(|x| x.ip.clone()))
                    } else {
                        app.sh
                            .devs
                            .lock()
                            .ok()
                            .and_then(|d| d.get(idx).map(|x| x.ip.clone()))
                    };
                    match ip {
                        Some(ip) => {
                            // 已连接那台的按钮是「断开」，别再对它发起一次握手
                            let (cur, ph) = {
                                let c = app.sh.ip.lock().map(|s| s.clone()).unwrap_or_default();
                                let p = app.sh.st.lock().map(|g| g.phase).unwrap_or(0);
                                (c, p)
                            };
                            if !cur.is_empty() && ip == cur && ph == 2 {
                                {
                                    let mut g = app.sh.st.lock().unwrap();
                                    g.msg = "正在断开…".into();
                                }
                                // 用户主动断开：别被自动连接立刻拉回来
                                app.sh.user_off.store(true, Ordering::Relaxed);
                                app.sh.want_drop.store(true, Ordering::Relaxed);
                            } else {
                                // 手动连这一台：只影响这一次。「本次启动不再自动连接」的标志不清，
                                // 掉线后仍不会自动拉回来，要恢复得重启程序
                                engine::connect_ip(&app.sh, &ip);
                            }
                        }
                        None => set_tip(app, "这台设备已经不在列表里了".into()),
                    }
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                H_ADEV0 | H_ADEV1 | H_ADEV2 | H_ADEV3 => {
                    // 拨的是「这一台要不要自动连」：按 target_id 记进配置，
                    // 设置里那个全局开关不受影响，账号下别的设备照旧按全局走
                    let idx = (hits_id - H_ADEV0) as usize;
                    let tid = app
                        .sh
                        .devs
                        .lock()
                        .ok()
                        .and_then(|d| d.get(idx).map(|x| x.tid.clone()))
                        .unwrap_or_default();
                    if tid.is_empty() {
                        set_tip(app, "这台还没扫到过身份，点「刷新设备列表」再来拨".into());
                    } else {
                        let on = engine::toggle_dev_auto(&app.sh, &tid);
                        set_tip(
                            app,
                            if on {
                                "这台恢复自动连接".to_string()
                            } else {
                                "这台不再自动连接（设置里的全局开关仍管着别的设备）".to_string()
                            },
                        );
                    }
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                H_SCAN => {
                    // 局域网搜索走全量扫描；同账号列表/启动时的刷新仍按账号过滤。
                    // 没网就不扫，直接把原因说出来，免得转一圈回来又是「没扫到」
                    if !engine::net_up() {
                        set_tip(app, "网络未连接，先连上 Wi-Fi 或热点".into());
                    } else if app.sh.scan_busy.load(Ordering::Relaxed) {
                        set_tip(app, "上一轮还在搜，等它出结果".into());
                    } else {
                        let page_now = *app.page.lock().unwrap();
                        let tab = *app.login_tab.lock().unwrap();
                        if page_now == 3 && tab == 2 {
                            engine::scan_all(Arc::clone(&app.sh));
                        } else {
                            engine::scan_lan(Arc::clone(&app.sh));
                        }
                    }
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                H_AUTO => {
                    // 没登录就不让拨：拨了也没有账号可连
                    let logged = {
                        let mut g = app.sh.cfg.lock().unwrap();
                        if g.account_token.is_empty() {
                            false
                        } else {
                            g.auto_connect = !g.auto_connect;
                            g.save();
                            true
                        }
                    };
                    if !logged {
                        set_tip(app, "请先登录 vivo 账号".into());
                    }
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                H_SW0 | H_SW1 | H_SW2 | H_SW3 | H_SW4 => {
                    let idx = hits_id - H_SW0;
                    let connected = app.sh.st.lock().map(|g| g.phase == 2).unwrap_or(false);
                    if !connected {
                        set_tip(app, "先连上手机再拨开关".into());
                    } else {
                        let mut st = [
                            app.sh.on_clip.load(Ordering::Relaxed),
                            app.sh.on_code.load(Ordering::Relaxed),
                            app.sh.on_notify.load(Ordering::Relaxed),
                            app.sh.on_brower.load(Ordering::Relaxed),
                            app.sh.on_pic.load(Ordering::Relaxed),
                        ];
                        st[idx as usize] = !st[idx as usize];
                        app.sh.set_relay(st[0], st[3], st[1], st[2], st[4]);
                        // 开关本身就在界面上，拨完自己就变了，状态栏不再重复报一句
                    }
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                H_NOTI_SET => {
                    // 官方那个「前往系统设置」：直接开 Windows 的通知设置页，打不开才说
                    if !engine::open_file("ms-settings:notifications") {
                        set_tip(app, "没能打开系统设置".into());
                    }
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                H_ICON_CLEAR => {
                    // 图标缓存随时能重取，删了不影响什么，不用二次确认
                    let n = engine::clear_icon_cache();
                    set_tip(
                        app,
                        if n > 0 {
                            format!("已清掉 {n} 个通知图标")
                        } else {
                            "图标缓存本来就是空的".to_string()
                        },
                    );
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                H_DIAG => {
                    let lines = diag_collect(&app.sh);
                    let bad = lines.iter().filter(|x| x.2 == 2).count();
                    *app.diag.lock().unwrap() = lines;
                    set_tip(
                        app,
                        if bad > 0 {
                            format!("检查完了，{bad} 项有问题")
                        } else {
                            "检查完了，都对得上".to_string()
                        },
                    );
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                id if id >= H_RDIR0 && id < H_RDIR0 + 5 => {
                    // 「打开所在文件夹」：文件还在就定位到它，不在了就退到父目录
                    let vi = (id - H_RDIR0) as usize;
                    let path = app
                        .rows
                        .lock()
                        .map(|r| r.get(vi).map(|x| x.path.clone()).unwrap_or_default())
                        .unwrap_or_default();
                    if !path.is_empty() && !reveal_file(&path) {
                        set_tip(app, "这个文件已经不在了".into());
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                }
                id if id >= H_ROPEN0 && id < H_ROPEN0 + 5 => {
                    let vi = (id - H_ROPEN0) as usize;
                    let path = app
                        .rows
                        .lock()
                        .map(|r| r.get(vi).map(|x| x.path.clone()).unwrap_or_default())
                        .unwrap_or_default();
                    if !path.is_empty() && !engine::open_file(&path) {
                        set_tip(app, "这个文件已经不在了".into());
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                }
                id if id >= H_OPENH0 && id < H_OPENH0 + 10 => {
                    // 第 vi 行现在对应哪条记录，看绘制时记下的映射
                    let vi = (id - H_OPENH0) as usize;
                    let idx = app.hist_map.lock().map(|m| m[vi.min(9)]).unwrap_or(0);
                    let (url, full, kind) = app
                        .sh
                        .hist
                        .lock()
                        .ok()
                        .and_then(|h| {
                            h.get(idx)
                                .map(|x| (x.url.clone(), x.full.clone(), x.kind))
                        })
                        .unwrap_or_default();
                    // 链接类用存下来的地址；剪贴板/通知这类从正文里挑一条链接
                    let target = if !url.is_empty() && kind != 0 && kind != 3 {
                        url
                    } else {
                        engine::pick_link(&full).unwrap_or_else(|| url.clone())
                    };
                    if !target.is_empty() {
                        let ok = if kind == 4 {
                            engine::open_file(&target)
                        } else {
                            engine::open_link(&target)
                        };
                        // 打开了就是打开了，用户自己看得见；只有打不开才说一句
                        if !ok {
                            set_tip(
                                app,
                                if kind == 4 {
                                    "这张图的缓存已经清掉了".to_string()
                                } else {
                                    "这条链接没能打开".into()
                                },
                            );
                            InvalidateRect(hwnd, std::ptr::null(), 0);
                        }
                    }
                }
                id if id >= H_COPYH0 && id < H_COPYH0 + 10 => {
                    let vi = (id - H_COPYH0) as usize;
                    let idx = app.hist_map.lock().map(|m| m[vi.min(9)]).unwrap_or(0);
                    let (full, text) = app
                        .sh
                        .hist
                        .lock()
                        .ok()
                        .and_then(|h| h.get(idx).map(|x| (x.full.clone(), x.text.clone())))
                        .unwrap_or_default();
                    // 老记录没有全量内容，退回摘要
                    let body = if full.is_empty() { text } else { full };
                    let ok = !body.is_empty() && engine::copy_text(&(*app).sh, &body);
                    // 复制成功不报：剪贴板里有了就是有了，失败才需要知道
                    if !ok {
                        set_tip(app, "没能复制，剪贴板可能被别的程序占着".into());
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                }
                id if id >= H_FS0 && id < H_FS0 + 3 => {
                    let cur = app.sh.cfg.lock().map(|g| g.font).unwrap_or(engine::FONT_DEFAULT);
                    let next = match id - H_FS0 {
                        // 一次一级，最小 9 号、最大 21.6 号（=基准的 1.8 倍）
                        0 => (cur - 1.0).max(engine::FONT_BASE * 0.75),
                        2 => (cur + 1.0).min(engine::FONT_BASE * 1.80),
                        _ => engine::FONT_DEFAULT,
                    };
                    // 收一下浮点误差，别存出 12.00000023841858 这种
                    let v = (next * 10.0).round() / 10.0;
                    if let Ok(mut g) = app.sh.cfg.lock() {
                        g.font = v;
                        g.save();
                    }
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                H_CLEARH => {
                    // 先问一句，删了回不来
                    *app.confirm_rows.lock().unwrap() = false;
                    *app.confirm.lock().unwrap() = true;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                H_CLEARROW => {
                    // 最近传输：只清这张列表，磁盘上的文件不动，确认框换成对应的文案
                    *app.confirm_rows.lock().unwrap() = true;
                    *app.confirm.lock().unwrap() = true;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                H_CFM_NO => {
                    *app.confirm.lock().unwrap() = false;
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                H_CFM_OK => {
                    *app.confirm.lock().unwrap() = false;
                    let rows_mode = *app.confirm_rows.lock().unwrap();
                    if rows_mode {
                        // 只丢记录。接收目录里的东西一个都不删，也不碰接力历史
                        let n = app.rows.lock().map(|mut r| {
                            let n = r.len();
                            r.clear();
                            n
                        })
                        .unwrap_or(0);
                        set_tip(app, format!("最近传输已清空 {n} 条记录，文件都还在"));
                    } else {
                        engine::clear_hist(&app.sh);
                        let gone = engine::clear_pic_cache();
                        *app.hist_scroll.lock().unwrap() = 0.0;
                        *app.tt.lock().unwrap() = (0, 0.0, 0.0, 0, false);
                        set_tip(
                            app,
                            if gone > 0 {
                                format!("接力记录已清空，图片缓存也删掉了 {gone} 张")
                            } else {
                                "接力记录已清空".into()
                            },
                        );
                    }
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                _ => {}
            }
            0
        }
        WM_COMMAND => {
            // 改名已经改走独立弹窗，主窗口不再处理编辑框通知
            let _ = (wp, lp);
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
                set_bar(app, "只支持拖入文件，不支持文件夹".into(), 2);
                InvalidateRect(hwnd, std::ptr::null(), 0);
                return 0;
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
                set_bar(app, shown, if ok { 1 } else { 2 });
                let mut rows = app.rows.lock().unwrap();
                for r in rows.iter_mut() {
                    if r.status == 0 {
                        r.status = if ok { 1 } else { 2 };
                    }
                }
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
                    let files: Vec<PathBuf> = s.split('\n').filter(|x| !x.is_empty()).map(PathBuf::from).collect();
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
                bring_to_front(hwnd);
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

fn main() {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
        // 先把通知应用标识登记上，系统设置里才有 vdrop 这一项
        notify::ensure_aumid();
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();

        let args: Vec<String> = std::env::args().skip(1).collect();
        // 托盘「重启应用」拉起的新进程带这个参数：此时旧进程正在退，锁还没放，
        // 得自己等一会儿再抢，别一上来就判定「已经在运行」
        let restarting = args.iter().any(|a| a == "--restart");
        let files: Vec<PathBuf> = args
            .iter()
            .filter(|a| !a.starts_with('-'))
            .map(PathBuf::from)
            .filter(|p| p.exists())
            .collect();
        if !files.is_empty() && forward_to_existing(&files) {
            return;
        }

        // 单实例：已经有一份在跑，就把它叫到前面来，不再开第二个窗口
        let mtx_name = wide("Local\\VdropSingleInstance");
        let mut tries = if restarting { 10 } else { 1 };
        let (_mtx, existing) = loop {
            let h = CreateMutexW(std::ptr::null(), 0, mtx_name.as_ptr());
            let taken = GetLastError() == ERROR_ALREADY_EXISTS;
            if !taken || tries <= 1 {
                break (h, taken);
            }
            tries -= 1;
            std::thread::sleep(std::time::Duration::from_millis(200));
        };
        if existing {
            let old = FindWindowW(wide("VdropMain").as_ptr(), std::ptr::null());
            if !old.is_null() {
                if !files.is_empty() {
                    forward_to_existing(&files);
                }
                bring_to_front(old);
                return;
            }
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
            hIcon: app_icon(false),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            0,
            cls.as_ptr(),
            wide("Vdrop").as_ptr(),
            WS_OVERLAPPEDWINDOW & !WS_MAXIMIZEBOX,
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
        // 任务栏按钮用的窗口图标
        SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, app_icon(false) as isize);
        SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, app_icon(true) as isize);
        let app_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut App;
        let dpi = if app_ptr.is_null() { 96 } else { (*app_ptr).dpi };
        resize_main_window(hwnd, dpi);
        round_corners(hwnd);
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
