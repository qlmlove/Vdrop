//! 协议核心：云端配对 → 10380 上的 WebSocket 长连接 → 同一 token 走 HTTPS 传文件。
//!
//! 这个模块不碰界面，只负责和手机说话。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};

use cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};

pub const GATEWAY: &str = "psuite.vivo.com.cn";
const USER_ID: &str = "71f6033b2caa9784";
pub const DEFAULT_PHONE_DIR: &str = "/storage/emulated/0/Download/vivo办公套件";

pub struct Qr {
    pub n: usize,
    pub cells: Vec<bool>,
}

/// 一条接力记录，给任务接力页下面那块「最近接力」用
#[derive(Clone)]
pub struct Hist {
    /// YYYY-MM-DD HH:MM:SS（12.96 起；更早的只有 HH:MM，加载时清掉）
    pub t: String,
    /// 0 剪贴板 / 1 浏览器链接 / 2 验证码 / 3 通知 / 4 图片
    pub kind: u8,
    /// 0 手机→电脑 / 1 电脑→手机
    pub dir: u8,
    /// 界面上显示的摘要（截断过，只用来显示）
    pub text: String,
    /// 完整内容：点「复制」放剪贴板、点「打开」都用它，不截断。
    /// 图片这一类存的是缓存文件路径
    pub full: String,
    /// 链接类才有，点「打开」用
    pub url: String,
}

/// 手机上推过来、要弹一条通知给用户自己决定的东西
#[derive(Clone)]
pub struct Relay {
    /// 0 链接 / 2 验证码 / 3 通知 / 4 图片
    pub kind: u8,
    /// 小窗顶上一行（谁发来的）
    pub title: String,
    /// 正文，界面上按一行省略
    pub body: String,
    /// 动作要用的东西：网址 / 验证码 / 图片路径
    pub payload: String,
    /// 通知类才有：手机上这条通知左边那张图（群头像/联系人头像/应用图标）的本地路径。
    /// 空就是没取到，通知左侧回落到应用自己的图标
    pub icon: String,
}

#[derive(Default)]
pub struct State {
    /// 0 未连接  1 等待扫码  2 已连接  3 出错
    pub phase: u8,
    pub msg: String,
    pub qr: Option<Qr>,
}

/// 局域网里发现的一台设备
#[derive(Clone)]
pub struct Dev {
    pub ip: String,
    pub name: String,
    /// 手机回报的脱敏账号（`138****5678`）。IP 用户看不出来是谁的手机，这个能
    pub acct: String,
    /// 设备侧报的 `target_id`（实测 `6e3adb`）：设备级、不随 IP 变。
    /// 「这台不自动连接」就按它记，换 IP 也不会丢
    pub tid: String,
}

/// 局域网搜索页用：不管账号是谁的，10191 应答就列出来，`own` 标出是不是本账号
#[derive(Clone)]
pub struct LanDev {
    pub ip: String,
    pub name: String,
    /// 手机回报的脱敏账号，用来区分是谁的手机
    pub acct: String,
    pub own: bool,
}

pub struct Shared {
    /// 局域网里扫出来的同账号设备（谁开着 10191 谁在）
    pub devs: Mutex<Vec<Dev>>,
    /// 局域网搜索页的全量结果（含别人的设备），own 标同账号
    pub all_devs: Mutex<Vec<LanDev>>,
    /// 局域网扫描是否在跑：按钮要变「搜索中…」并置灰，界面不能一直挂着「正在扫描」
    pub scan_busy: AtomicBool,
    /// 引擎那边改了要显示的东西，界面下一圈重画
    pub dirty: AtomicBool,
    pub st: Mutex<State>,
    pub token: Mutex<String>,
    pub ip: Mutex<String>,
    pub phone_dir: Mutex<String>,
    pub phone_name: Mutex<String>,
    pub phone_user: Mutex<String>,
    /// 最近一次配对用的 sid，手机换 IP 后靠它重新取地址
    pub sid: Mutex<String>,
    pub cfg: Mutex<Config>,
    /// 状态栏那一句话，全程序只有这一份：(文案, 样式, 写入时刻 HH:MM:SS)。
    /// 任何想说话的代码都往这里写，界面照着画，写完盖掉上一句
    pub bar: Mutex<(String, u8, String)>,
    /// 手机发过来的文件，界面每轮取走，补进「最近传输」那几行（名字 + 字节数 + 落盘路径）
    pub recv_rows: Mutex<Vec<(String, u64, String)>>,
    /// 要发到手机 WS 上的文本，由保活线程每圈取走发送
    pub outbox: Mutex<Vec<String>>,
    pub want_pair: AtomicBool,
    /// 用户点了“断开连接”，保活线程看到就主动关闭 WS
    pub want_drop: AtomicBool,
    pub stop: AtomicBool,
    /// 自动连接的一轮「认领」正在跑：同一时刻只跑一轮，别每个 tick 各起一个
    pub auto_busy: AtomicBool,
    /// 用户自己点了「断开」，或手机上主动点了拒绝：本次软件启动期间不再主动自动连接。
    /// 他手动点「连接」仍然连得上，只是掉线后不会再被自动拉回来；只有重启程序才清掉这个标志
    pub user_off: AtomicBool,
    /// 上一次全段扫网的时间点：单点探路可以每 2 秒一次，全段 /24 扫要隔开，别把本机网络拖住
    pub auto_scan_at: Mutex<Option<std::time::Instant>>,
    /// 本次连接是否已经告诉手机「电脑能接浏览器链接」
    pub relay_brower: AtomicBool,
    /// 最近一次从手机接过来的链接
    pub last_link: Mutex<String>,
    /// 这一轮的会话是免扫码直连拿来的（手机侧对应 WLAN），否则是扫码（SCAN）
    pub pair_mode: AtomicBool,
    /// 手机分享过来的纯文字已经进过电脑剪贴板
    pub relay_clip: AtomicBool,
    /// 最近一次接过来的文字（夹到 80 字，给界面显示）
    pub last_clip: Mutex<String>,
    /// 手机回报的：剪贴板接力这台电脑是开着的
    pub feat_clip: AtomicBool,
    /// 手机回报的：浏览器链接接力这台电脑是开着的
    pub feat_brower: AtomicBool,
    /// 任务接力最近几条记录，新记录插在最前面
    pub hist: Mutex<Vec<Hist>>,
    /// 收到 browser: / 验证码 / 通知 / picture: 帧后等着弹窗的内容，界面每圈取走一条
    pub popup: Mutex<Option<Relay>>,
    /// 界面上五个开关：剪贴板 / 浏览器链接 / 验证码 / 通知 / 图片，默认都开
    pub on_clip: AtomicBool,
    pub on_brower: AtomicBool,
    pub on_code: AtomicBool,
    pub on_notify: AtomicBool,
    pub on_pic: AtomicBool,
    /// 最近一条验证码和它的签名（比如银行名），后面来的通知里含这段就丢掉，免得同一条弹两遍
    pub last_code: Mutex<(String, String)>,
    /// 最近一次同步过的剪贴板全文（双向都记），用来防来回推同一条内容
    pub clip_echo: Mutex<String>,
}

/// 自动重连连续失败次数，只用于日志降噪（不必每 3 秒写一行）
static AUTO_TRIES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// 全局实例：8904 的收包线程手里只有监听 socket，没有 Shared，
/// 手机从那条通道推来的剪贴板要落历史、进剪贴板，就得从这里拿
static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();

/// 8904 上给手机的 hello 只发一次，避免手机回 business=100 时又触发一轮
static HELLO_SENT: AtomicBool = AtomicBool::new(false);

/// 手机从 8904 推来的剪贴板：解密后写进电脑剪贴板，并记一条接力历史
fn relay_take_clip(text: String) {
    let Some(sh) = SHARED.get() else {
        log("[relay] 收到剪贴板但实例还没就绪，丢弃");
        return;
    };
    if !sh.on_clip.load(Ordering::Relaxed) {
        log("[relay] 剪贴板接力开关是关的，收到也丢掉");
        return;
    }
    let echoed = sh
        .clip_echo
        .lock()
        .map(|e| clip_same(&e, &text))
        .unwrap_or(false);
    if echoed {
        log("[relay] 手机回显同一段内容，忽略");
        return;
    }
    log(&format!("[relay] 手机剪贴板 {} 字", text.chars().count()));
    set_clipboard(&text);
    if let Ok(mut echo) = sh.clip_echo.lock() {
        *echo = text.clone();
    }
    let brief: String = text.chars().take(80).collect();
    *sh.last_clip.lock().unwrap() = brief.clone();
    push_hist(sh, 0, 0, brief, text, String::new());
    sh.relay_clip.store(true, Ordering::Relaxed);
    say(sh, "手机复制的内容已放进剪贴板", 1);
}

/// 断线后要不要自己重连：必须「已登录账号」且「自动连接同账号设备」开着
fn auto_allowed(sh: &Arc<Shared>) -> bool {
    let c = sh.cfg.lock().unwrap();
    !c.account_token.is_empty() && c.auto_connect
}

/// 这一刻该不该去自动连接：账号登着、开关开着、用户没手动断开也没在手机上拒绝过、而且现在有网。
/// 四个条件缺一个就什么都不做——不连接、也不扫描
fn auto_wanted(sh: &Arc<Shared>) -> bool {
    if sh.user_off.load(Ordering::Relaxed) {
        return false;
    }
    if !auto_allowed(sh) {
        return false;
    }
    net_up()
}

impl Shared {
    pub fn new() -> Arc<Self> {
        let cfg = Config::load();
        let phone_dir = cfg.phone_dir.clone();
        // 手机连 PC 的 relay/vdfs 口，先把监听开起来并报给手机
        spawn_relay_probe();
        // 上次连过的设备只记地址：真正的会话 token 每次由 10191 预握手现取，
        // 老会话讲完就废，不存在“存着下次接着用”这回事
        // 启动时要不要接着连上次的设备：必须「已登录账号」且「自动连接同账号设备」开着。
        // 没登录或开关关着，启动就是干净的未连接状态，绝不自己发起连接。
        let last_ip = if !cfg.account_token.is_empty() && cfg.auto_connect {
            cfg.last_ip.clone()
        } else {
            String::new()
        };
        // 上次连过的设备先摆进列表，界面第一帧就有东西可点，扫描到了再刷新
        let seed_devs = if !cfg.account_token.is_empty() && !cfg.last_ip.is_empty() {
            vec![Dev {
                ip: cfg.last_ip.clone(),
                name: if cfg.last_name.is_empty() {
                    "vivo 手机".to_string()
                } else {
                    cfg.last_name.clone()
                },
                acct: String::new(),
                // 还没扫到过，设备级身份未知：拨不动「自动连接」，按允许处理
                tid: String::new(),
            }]
        } else {
            Vec::new()
        };
        let me = Arc::new(Self {
            devs: Mutex::new(seed_devs),
            all_devs: Mutex::new(Vec::new()),
            scan_busy: AtomicBool::new(false),
            dirty: AtomicBool::new(false),
            st: Mutex::new(State {
                phase: 0,
                msg: "未连接".into(),
                qr: None,
            }),
            token: Mutex::new(String::new()),
            ip: Mutex::new(last_ip),
            phone_dir: Mutex::new(phone_dir),
            phone_name: Mutex::new(String::new()),
            phone_user: Mutex::new(String::new()),
            sid: Mutex::new(String::new()),
            cfg: Mutex::new(cfg),
            bar: Mutex::new((String::new(), 0, String::new())),
            recv_rows: Mutex::new(Vec::new()),
            outbox: Mutex::new(Vec::new()),
            want_pair: AtomicBool::new(false),
            want_drop: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            auto_busy: AtomicBool::new(false),
            user_off: AtomicBool::new(false),
            auto_scan_at: Mutex::new(None),
            relay_brower: AtomicBool::new(false),
            last_link: Mutex::new(String::new()),
            pair_mode: AtomicBool::new(false),
            relay_clip: AtomicBool::new(false),
            last_clip: Mutex::new(String::new()),
            feat_clip: AtomicBool::new(false),
            feat_brower: AtomicBool::new(false),
            hist: Mutex::new(load_hist()),
            popup: Mutex::new(None),
            on_clip: AtomicBool::new(true),
            on_brower: AtomicBool::new(true),
            on_code: AtomicBool::new(true),
            on_notify: AtomicBool::new(true),
            on_pic: AtomicBool::new(true),
            last_code: Mutex::new((String::new(), String::new())),
            clip_echo: Mutex::new(String::new()),
        });
        let _ = SHARED.set(me.clone());
        me
    }

    /// 上次的设备还在配置里，就把它的地址拿出来先试一次（token 由预握手现取）
    pub fn resume(&self) -> Option<String> {
        let (ip, name, allowed) = {
            let c = self.cfg.lock().unwrap();
            // 只有登录了账号、且「自动连接同账号设备」打开，才允许启动时接着连上次的设备
            let ok = !c.account_token.is_empty() && c.auto_connect;
            (c.last_ip.clone(), c.last_name.clone(), ok)
        };
        if !allowed || ip.trim().is_empty() {
            return None;
        }
        *self.ip.lock().unwrap() = ip.clone();
        *self.token.lock().unwrap() = String::new();
        Some(if name.is_empty() { ip } else { name })
    }

    /// 连上以后把地址和手机名记进配置，下次启动直接问这台手机要不要连
    pub fn remember(&self, ip: &str) {
        let pname = self.phone_name.lock().map(|s| s.clone()).unwrap_or_default();
        let mut c = self.cfg.lock().unwrap();
        // 刚建连时设备名可能还没推过来，别拿空值把上次记下的名字冲掉
        let name = if pname.is_empty() { c.last_name.clone() } else { pname };
        if c.last_ip != ip || c.last_name != name {
            c.last_ip = ip.to_string();
            c.last_name = name;
            c.save();
        }
    }

    /// 界面上称呼这台手机时用：当前会话的设备名 → 上次连过的设备名 → “手机”
    pub fn display_name(&self) -> String {
        let live = self.phone_name.lock().map(|s| s.clone()).unwrap_or_default();
        if !live.is_empty() {
            return live;
        }
        let last = self.cfg.lock().map(|c| c.last_name.clone()).unwrap_or_default();
        if last.is_empty() {
            "手机".to_string()
        } else {
            last
        }
    }

    pub fn set_state(&self, phase: u8, msg: &str) {
        {
            let mut g = self.st.lock().unwrap();
            g.phase = phase;
            g.msg = msg.to_string();
            if phase != 1 {
                g.qr = None;
            }
        }
        // 连接类事件也算通知：正在连的蓝色写着，连上绿色、失败红色。
        // 状态栏这几句都带上设备名，光说「已连接」看不出连的是谁；
        // 登录页的二维码流程不往状态栏挤（那几句话页面里已经写着）
        let name = self.display_name();
        match phase {
            1 => {
                let conn = msg.starts_with("正在连接")
                    || msg.contains("重连")
                    || msg.contains("重新寻找");
                if conn {
                    let text = if msg.contains("允许") {
                        format!("正在连接 {name}… 手机上点「允许」")
                    } else {
                        format!("正在连接 {name}…")
                    };
                    say(self, &text, 3);
                }
            }
            2 => say(self, &format!("已连接 {name}"), 1),
            3 => {
                // 已经说清「连不上 X：原因」的句子原样用；二维码/会话那类失败也照原文
                let whole = msg.contains("连不上")
                    || msg.contains("二维码")
                    || msg.contains("会话")
                    || msg.contains("等待手机");
                let text = if whole {
                    msg.to_string()
                } else {
                    format!("连接 {name} 失败：{msg}")
                };
                say(self, &text, 2);
            }
            0 => {
                // 手动断开要说一声，不然状态栏还挂着上一句「已连接 X」
                if msg.contains("断开") {
                    say(self, &format!("已断开 {name}"), 0);
                }
            }
            _ => {}
        }
    }

    fn snapshot(&self) -> (String, String) {
        (
            self.ip.lock().unwrap().clone(),
            self.token.lock().unwrap().clone(),
        )
    }
}

// ---------------- TLS（接受自签证书） ----------------

#[derive(Debug)]
struct NoVerify;

impl ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _e: &CertificateDer<'_>,
        _i: &[CertificateDer<'_>],
        _n: &ServerName<'_>,
        _o: &[u8],
        _t: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _m: &[u8],
        _c: &CertificateDer<'_>,
        _d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _m: &[u8],
        _c: &CertificateDer<'_>,
        _d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::ED25519,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
        ]
    }
}

fn cfg() -> Arc<ClientConfig> {
    Arc::new(
        ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerify))
            .with_no_client_auth(),
    )
}

fn tls(host: &str, addr: SocketAddr, timeout: Duration) -> Result<StreamOwned<ClientConnection, TcpStream>, String> {
    let tcp = TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("连接 {host} 失败: {e}"))?;
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_read_timeout(Some(timeout));
    let _ = tcp.set_write_timeout(Some(timeout));
    let name = ServerName::try_from(host.to_string()).map_err(|e| e.to_string())?;
    let conn = ClientConnection::new(cfg(), name).map_err(|e| e.to_string())?;
    let mut io = StreamOwned::new(conn, tcp);
    io.conn.complete_io(&mut io.sock).map_err(|e| format!("TLS 失败: {e}"))?;
    Ok(io)
}

fn resolve(host: &str, port: u16) -> Result<SocketAddr, String> {
    format!("{host}:{port}")
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or_else(|| "地址解析失败".to_string())
}

// ---------------- HTTP ----------------

pub struct Resp {
    pub status: u16,
    pub body: Vec<u8>,
}

fn http_round(
    io: &mut StreamOwned<ClientConnection, TcpStream>,
    method: &str,
    path: &str,
    host: &str,
    headers: &[(&str, String)],
    body: Option<&[u8]>,
    chunked: bool,
) -> Result<Resp, String> {
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nAccept: */*\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if chunked {
        req.push_str("Transfer-Encoding: chunked\r\n");
    } else if let Some(b) = body {
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    req.push_str("\r\n");
    io.write_all(req.as_bytes()).map_err(|e| format!("发送失败: {e}"))?;
    if let Some(b) = body {
        if chunked {
            for part in b.chunks(64 * 1024) {
                io.write_all(format!("{:x}\r\n", part.len()).as_bytes())
                    .map_err(|e| e.to_string())?;
                io.write_all(part).map_err(|e| e.to_string())?;
                io.write_all(b"\r\n").map_err(|e| e.to_string())?;
            }
            io.write_all(b"0\r\n\r\n").map_err(|e| e.to_string())?;
        } else {
            io.write_all(b).map_err(|e| format!("发送失败: {e}"))?;
        }
    }
    let _ = io.flush();

    // 先只读到响应头结束，再按 Content-Length / chunked 判断正文收完没有。
    // 旧版是一直读到连接关闭，手机不回 FIN 就得干等到超时，发送前后各卡好几秒。
    let mut raw = Vec::new();
    let mut buf = [0u8; 32768];
    let head_end = loop {
        if let Some(p) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        match io.read(&mut buf) {
            Ok(0) => return Err("连接在响应头之前就关了".into()),
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(e) => return Err(format!("读取失败: {e}")),
        }
        if raw.len() > 4 * 1024 * 1024 {
            return Err("响应头过大".into());
        }
    };

    let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
    let lower = head.to_ascii_lowercase();
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let mut body = raw[head_end + 4..].to_vec();

    if lower.contains("transfer-encoding: chunked") {
        loop {
            if let Some(done) = dechunk_try(&body) {
                body = done;
                break;
            }
            match io.read(&mut buf) {
                Ok(0) => {
                    body = dechunk(&body);
                    break;
                }
                Ok(n) => body.extend_from_slice(&buf[..n]),
                Err(e) => return Err(format!("读取失败: {e}")),
            }
        }
    } else if let Some(cl) = content_length(&head) {
        while body.len() < cl {
            match io.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&buf[..n]),
                Err(e) => return Err(format!("读取失败: {e}")),
            }
        }
        body.truncate(cl);
    } else {
        loop {
            match io.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&buf[..n]),
                Err(e) => return Err(format!("读取失败: {e}")),
            }
        }
    }
    Ok(Resp { status, body })
}

fn content_length(head: &str) -> Option<usize> {
    for line in head.lines() {
        let l = line.to_ascii_lowercase();
        if let Some(v) = l.strip_prefix("content-length:") {
            return v.trim().parse().ok();
        }
    }
    None
}

/// 收到完整的 chunked 正文就返回解包结果，否则 None
fn dechunk_try(s: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut rest = s;
    loop {
        let p = rest.windows(2).position(|w| w == b"\r\n")?;
        let line = String::from_utf8_lossy(&rest[..p]).to_string();
        let size = usize::from_str_radix(line.trim(), 16).ok()?;
        rest = &rest[p + 2..];
        if size == 0 {
            return Some(out);
        }
        if rest.len() < size + 2 {
            return None;
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
}

fn dechunk(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = s;
    loop {
        let Some(p) = rest.windows(2).position(|w| w == b"\r\n") else { break };
        let line = String::from_utf8_lossy(&rest[..p]).to_string();
        let size = usize::from_str_radix(line.trim(), 16).unwrap_or(0);
        rest = &rest[p + 2..];
        if size == 0 || rest.len() < size {
            if size != 0 {
                out.extend_from_slice(rest);
            }
            break;
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size..];
        if rest.starts_with(b"\r\n") {
            rest = &rest[2..];
        }
    }
    out
}

fn id_hex(n: usize) -> String {
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e37)
        ^ ((std::process::id() as u64) << 32);
    let mut s = String::new();
    for _ in 0..n {
        seed ^= seed >> 12;
        seed ^= seed << 25;
        seed ^= seed >> 27;
        let v = seed.wrapping_mul(0x2545F4914F6CDD1D);
        s.push(b"0123456789abcdef"[(v % 16) as usize] as char);
    }
    s
}

fn uuid() -> String {
    let h = id_hex(32);
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

// ---------------- 日志（只写程序目录） ----------------

static LOG_PATH: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// 状态栏只认这一句话的写法：谁能说就往里写，后写的盖掉先写的。
/// 状态栏那行一直在画这个变量，没有人排队、没有计时消失。
/// 连接类事件（正在连接 / 已连接 / 连接失败）同样走这里，它们只是消息的一种，
/// 不单独占右半栏
pub fn say(sh: &Shared, text: &str, kind: u8) {
    let time = {
        use windows_sys::Win32::Foundation::SYSTEMTIME;
        use windows_sys::Win32::System::SystemInformation::GetLocalTime;
        unsafe {
            let mut t: SYSTEMTIME = std::mem::zeroed();
            GetLocalTime(&mut t);
            format!("{:02}:{:02}:{:02}", t.wHour, t.wMinute, t.wSecond)
        }
    };
    if let Ok(mut g) = sh.bar.lock() {
        *g = (text.to_string(), kind, time);
    }
    sh.dirty.store(true, Ordering::Relaxed);
}

/// 日志抬头：YYYY-MM-DD HH:MM:SS.mmm（本地时间）
fn log_stamp() -> String {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    unsafe {
        let mut t: SYSTEMTIME = std::mem::zeroed();
        GetLocalTime(&mut t);
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
        )
    }
}

const LOG_MAX: u64 = 2_000_000; // 单文件上限 2MB，超了就轮转成 .1

/// 日志里的密钥只留前 6 位后再打
fn redact(s: &str) -> String {
    const KEYS: [&str; 6] = [
        "\"key\":\"",
        "\"key\": \"",
        "\"iv\":\"",
        "\"iv\": \"",
        "key=",
        "iv=",
    ];
    if !KEYS.iter().any(|k| s.contains(k)) {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 16);
    let mut rest = s;
    loop {
        let mut best: Option<(usize, &str)> = None;
        for k in KEYS {
            if let Some(p) = rest.find(k) {
                if best.map_or(true, |(bp, _)| p < bp) {
                    best = Some((p, k));
                }
            }
        }
        let Some((p, k)) = best else {
            out.push_str(rest);
            break;
        };
        let after = p + k.len();
        out.push_str(&rest[..after]);
        let tail = &rest[after..];
        let end = if k.starts_with('"') {
            tail.find('"').unwrap_or(tail.len())
        } else {
            tail
                .find(|c: char| c == ' ' || c == ',' || c == '}' || c == '\n' || c == '"')
                .unwrap_or(tail.len())
        };
        let val = &tail[..end];
        if val.chars().count() > 6 {
            out.extend(val.chars().take(6));
            out.push_str("***");
        } else {
            out.push_str(val);
        }
        rest = &tail[end..];
    }
    out
}

pub fn log(msg: &str) {
    let p = LOG_PATH.get_or_init(|| {
        let exe = std::env::current_exe().unwrap_or_default();
        exe.parent()
            .map(|d| d.join("Vdrop.log"))
            .unwrap_or_else(|| std::path::PathBuf::from("Vdrop.log"))
    });
    if let Ok(md) = std::fs::metadata(p) {
        if md.len() > LOG_MAX {
            let mut bak = p.clone().into_os_string();
            bak.push(".1");
            let _ = std::fs::rename(p, std::path::PathBuf::from(bak));
        }
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "[{}] {}", log_stamp(), redact(msg));
    }
}

// 同样的文本帧连续来（例如每秒一条 {"state":"normal"}）只记首条，
// 内容变了再补一行"重复 N 次"，避免心跳把日志刷满
static WS_LAST: std::sync::Mutex<Option<(String, u32)>> = std::sync::Mutex::new(None);

fn log_ws_text(brief: &str) {
    // 链路心跳（手机每几秒发一条 {"state":"normal"}）不记，状态变了才记
    if brief.trim() == r#"{"state":"normal"}"# {
        return;
    }
    let mut flush: Option<(String, u32)> = None;
    {
        let mut g = match WS_LAST.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        match g.as_mut() {
            Some((prev, n)) if prev == brief => {
                *n += 1;
                return;
            }
            Some((prev, n)) => {
                if *n > 1 {
                    flush = Some((prev.chars().take(160).collect(), *n));
                }
                *g = Some((brief.to_string(), 1));
            }
            None => {
                *g = Some((brief.to_string(), 1));
            }
        }
    }
    if let Some((head, times)) = flush {
        log(&format!("[ws] <- 上面「{head}」连续出现 {times} 次，只记首条"));
    }
    log(&format!("[ws] <- {brief}"));
}
// ---------------- 云端配对 ----------------

fn gw(method: &str, path: &str, headers: &[(&str, String)], body: Option<&[u8]>) -> Result<Resp, String> {
    let addr = resolve(GATEWAY, 443)?;
    let mut io = tls(GATEWAY, addr, Duration::from_secs(10))?;
    http_round(&mut io, method, path, GATEWAY, headers, body, false)
}

/// 面向 passport 等 Web 接口的一次性 HTTPS POST（连完即断）。
pub fn https_post(host: &str, path: &str, headers: Vec<(String, String)>, body: Vec<u8>) -> Result<Resp, String> {
    let addr = resolve(host, 443)?;
    let mut io = tls(host, addr, Duration::from_secs(15))?;
    let owned: Vec<(String, String)> = headers;
    let refs: Vec<(&str, String)> = owned.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    http_round(&mut io, "POST", path, host, &refs, Some(&body), false)
}

struct WinHttpHandle(*mut core::ffi::c_void);
impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Networking::WinHttp::WinHttpCloseHandle(self.0) };
    }
}

/// 走系统 WinHTTP 的 HTTPS POST。
/// 登录等公网接口走这里，程序里就不存在自己拼的 TLS 栈直连 443 的行为。
/// passport 那套接口靠 cookie 认会话：申请码时下发的 cookie 必须跟着后续查询走，
/// 否则确认完了服务端也不知道该把 token 发给谁。只按 host 存，不跨站发。
static COOKIE_JAR: Mutex<Vec<(String, String, String)>> = Mutex::new(Vec::new());

pub fn winhttp_post(
    host: &str,
    path: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> Result<Resp, String> {
    use windows_sys::Win32::Networking::WinHttp::*;
    unsafe {
        let agent: Vec<u16> = "Vdrop/1.0\0".encode_utf16().collect();
        let sess = WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        );
        if sess.is_null() {
            return Err("WinHttpOpen 失败".into());
        }
        let _s = WinHttpHandle(sess);

        let hostw: Vec<u16> = host.encode_utf16().chain(std::iter::once(0)).collect();
        let conn = WinHttpConnect(sess, hostw.as_ptr(), 443, 0);
        if conn.is_null() {
            return Err("WinHttpConnect 失败".into());
        }
        let _c = WinHttpHandle(conn);

        let verb: Vec<u16> = "POST\0".encode_utf16().collect();
        let pathw: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let req = WinHttpOpenRequest(
            conn,
            verb.as_ptr(),
            pathw.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if req.is_null() {
            return Err("WinHttpOpenRequest 失败".into());
        }
        let _r = WinHttpHandle(req);

        let mut hs = String::new();
        {
            let jar = COOKIE_JAR.lock().unwrap();
            let ck: Vec<String> = jar
                .iter()
                .filter(|(h, _, _)| h == host)
                .map(|(_, k, v)| format!("{k}={v}"))
                .collect();
            if !ck.is_empty() {
                hs.push_str(&format!("Cookie: {}\r\n", ck.join("; ")));
            }
        }
        for (k, v) in headers {
            hs.push_str(&format!("{k}: {v}\r\n"));
        }
        if !hs.is_empty() {
            let hsw: Vec<u16> = hs.encode_utf16().collect();
            let _ = WinHttpAddRequestHeaders(
                req,
                hsw.as_ptr(),
                hs.len() as u32,
                WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
            );
        }

        if WinHttpSendRequest(
            req,
            std::ptr::null(),
            0,
            body.as_ptr() as *const core::ffi::c_void,
            body.len() as u32,
            body.len() as u32,
            0,
        ) == 0
        {
            return Err(format!(
                "WinHttpSendRequest 失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        if WinHttpReceiveResponse(req, std::ptr::null_mut()) == 0 {
            return Err(format!(
                "WinHttpReceiveResponse 失败: {}",
                std::io::Error::last_os_error()
            ));
        }

        let mut status: u32 = 0;
        let mut sz: u32 = 4;
        let _ = WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            &mut status as *mut u32 as *mut core::ffi::c_void,
            &mut sz,
            std::ptr::null_mut(),
        );

        // 收下 Set-Cookie，下次同 host 请求原样带回
        {
            let mut hl: u32 = 0;
            let _ = WinHttpQueryHeaders(
                req,
                WINHTTP_QUERY_RAW_HEADERS_CRLF,
                std::ptr::null(),
                std::ptr::null_mut(),
                &mut hl,
                std::ptr::null_mut(),
            );
            if hl > 0 {
                let mut hb = vec![0u16; hl as usize / 2 + 1];
                let mut hl2 = hl;
                if WinHttpQueryHeaders(
                    req,
                    WINHTTP_QUERY_RAW_HEADERS_CRLF,
                    std::ptr::null(),
                    hb.as_mut_ptr() as *mut core::ffi::c_void,
                    &mut hl2,
                    std::ptr::null_mut(),
                ) != 0
                {
                    let raw = String::from_utf16_lossy(&hb[..hl2 as usize / 2]);
                    let mut jar = COOKIE_JAR.lock().unwrap();
                    for line in raw.split("\r\n") {
                        let Some(rest) = line.strip_prefix("Set-Cookie:") else {
                            continue;
                        };
                        let kv = rest.split(';').next().unwrap_or("").trim();
                        let Some(eq) = kv.find('=') else { continue };
                        let k = kv[..eq].trim().to_string();
                        let v = kv[eq + 1..].trim().to_string();
                        if k.is_empty() {
                            continue;
                        }
                        match jar.iter_mut().find(|(h, kk, _)| h == host && *kk == k) {
                            Some(slot) => slot.2 = v,
                            None => jar.push((host.to_string(), k, v)),
                        }
                    }
                }
            }
        }

        let mut out: Vec<u8> = Vec::new();
        loop {
            let mut avail: u32 = 0;
            if WinHttpQueryDataAvailable(req, &mut avail) == 0 || avail == 0 {
                break;
            }
            let mut buf = vec![0u8; avail as usize];
            let mut got: u32 = 0;
            if WinHttpReadData(
                req,
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                avail,
                &mut got,
            ) == 0
            {
                break;
            }
            buf.truncate(got as usize);
            out.extend_from_slice(&buf);
        }

        Ok(Resp {
            status: status as u16,
            body: out,
        })
    }
}

fn get_sid() -> Result<String, String> {
    let r = gw("GET", "/vbusiness/scan/sid", &[("userId", USER_ID.to_string())], None)?;
    let v: serde_json::Value =
        serde_json::from_slice(&r.body).map_err(|e| format!("sid 解析失败: {e}"))?;
    if v.get("code").and_then(|c| c.as_i64()) != Some(0) {
        return Err(format!("sid 接口返回异常: {}", String::from_utf8_lossy(&r.body)));
    }
    v["data"]["sid"].as_str().map(String::from).ok_or_else(|| "没有 sid".into())
}

fn poll_phone(sid: &str) -> Result<(String, serde_json::Value), String> {
    let body = format!("{{\"sid\":\"{sid}\"}}");
    let mut last = String::new();
    for _ in 0..60 {
        std::thread::sleep(Duration::from_millis(1500));
        let r = match gw(
            "POST",
            "/vbusiness/scan/getPhone",
            &[("userId", USER_ID.to_string()), ("Content-Type", "application/json".into())],
            Some(body.as_bytes()),
        ) {
            Ok(r) => r,
            Err(e) => {
                last = e;
                continue;
            }
        };
        let text = String::from_utf8_lossy(&r.body).to_string();
        let v: serde_json::Value = match serde_json::from_slice(&r.body) {
            Ok(v) => v,
            Err(_) => continue,
        };
        match v.get("code").and_then(|c| c.as_i64()) {
            Some(0) => {
                let mut data = v["data"].clone();
                if let Some(s) = data.as_str().map(String::from) {
                    if let Ok(inner) = serde_json::from_str::<serde_json::Value>(&s) {
                        data = inner;
                    }
                }
                let ip = match data.get("ip") {
                    Some(serde_json::Value::Array(a)) => a
                        .iter()
                        .filter_map(|x| x.as_str())
                        .find(|s| {
                            s.starts_with("192.168.") || s.starts_with("10.") || s.starts_with("172.")
                        })
                        .unwrap_or("")
                        .to_string(),
                    Some(serde_json::Value::String(s)) => s.clone(),
                    _ => String::new(),
                };
                if ip.is_empty() {
                    return Err("手机没上报局域网地址".into());
                }
                return Ok((ip, data));
            }
            Some(10003) => continue,
            _ => {
                last = text;
                continue;
            }
        }
    }
    Err(format!("等待超时 {last}"))
}

/// 手机换了局域网 IP 之后，用同一个 sid 再问一次当前地址（只问一次）
fn fetch_ip(sid: &str) -> Option<String> {
    if sid.is_empty() {
        return None;
    }
    let body = format!("{{\"sid\":\"{sid}\"}}");
    let r = gw(
        "POST",
        "/vbusiness/scan/getPhone",
        &[("userId", USER_ID.to_string()), ("Content-Type", "application/json".into())],
        Some(body.as_bytes()),
    )
    .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&r.body).ok()?;
    if v.get("code").and_then(|c| c.as_i64()) != Some(0) {
        return None;
    }
    let mut data = v["data"].clone();
    if let Some(s) = data.as_str().map(String::from) {
        if let Ok(inner) = serde_json::from_str::<serde_json::Value>(&s) {
            data = inner;
        }
    }
    let ip = match data.get("ip") {
        Some(serde_json::Value::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str())
            .find(|s| s.starts_with("192.168.") || s.starts_with("10.") || s.starts_with("172."))
            .unwrap_or("")
            .to_string(),
        Some(serde_json::Value::String(s)) => s.clone(),
        _ => String::new(),
    };
    if ip.is_empty() {
        None
    } else {
        Some(ip)
    }
}

/// 生成二维码并等手机扫，成功即写入 ip/token
fn do_pair(sh: &Arc<Shared>) {
    sh.set_state(1, "正在生成二维码…");
    let token = id_hex(64);
    let (mac, device, name) = {
        let c = sh.cfg.lock().unwrap();
        (c.mac.clone(), c.device.clone(), c.name.clone())
    };
    let sid = match get_sid() {
        Ok(s) => s,
        Err(e) => {
            sh.set_state(3, &format!("获取会话失败: {e}"));
            return;
        }
    };
    // mac 留空时不下发这个参数（官方未登录时也是 mac= 空）
    let url = if mac.trim().is_empty() {
        format!(
            "https://{GATEWAY}/vbusiness?s={sid}&f=pc&t={token}&u=&d={name}&mac=&ls=false&pb=0&id={device}"
        )
    } else {
        format!(
            "https://{GATEWAY}/vbusiness?s={sid}&f=pc&t={token}&u=&d={name}&mac={}&ls=false&pb=0&id={device}",
            mac.to_lowercase()
        )
    };
    *sh.sid.lock().unwrap() = sid.clone();

    log(&format!("[pair] sid={sid} token={}", &token[..8]));
    log(&format!("[pair] url={url}"));
    match qrcode::QrCode::new(url.as_bytes()) {
        Ok(code) => {
            let n = code.width();
            let cells = code
                .to_colors()
                .into_iter()
                .map(|c| c == qrcode::Color::Dark)
                .collect();
            {
                let mut g = sh.st.lock().unwrap();
                g.phase = 1;
                g.msg = "请用手机扫描二维码".into();
                g.qr = Some(Qr { n, cells });
            }
        }
        Err(e) => {
            sh.set_state(3, &format!("二维码生成失败: {e}"));
            return;
        }
    }

    match poll_phone(&sid) {
        Ok((ip, data)) => {
            log(&format!("[pair] 手机上报 ip={ip} data={data}"));
            *sh.ip.lock().unwrap() = ip.clone();
            *sh.token.lock().unwrap() = token;
            // 这一轮的 token 是扫码换来的，手机侧看到的连接方式是扫码
            sh.pair_mode.store(false, Ordering::Relaxed);
            if let Some(u) = data.get("userName").and_then(|x| x.as_str()) {
                *sh.phone_user.lock().unwrap() = u.to_string();
            }
            if let Some(d) = data.get("deviceName").and_then(|x| x.as_str()) {
                *sh.phone_name.lock().unwrap() = d.to_string();
            }
            // 扫码那条回包有时也带 open_id，能拿到就一起存下
            for k in ["openId", "open_Id"] {
                if let Some(oid) = data.get(k).and_then(|x| x.as_str()) {
                    if !oid.trim().is_empty() {
                        let mut c = sh.cfg.lock().unwrap();
                        if c.account_open_id != oid {
                            c.account_open_id = oid.to_string();
                            c.save();
                        }
                    }
                }
            }
            sh.set_state(2, &format!("已连接 {ip}"));
        }
        Err(e) => {
            // 二维码过期就静默换一张，别把用户扔到错误页
            if e.starts_with("等待超时") {
                sh.set_state(1, "二维码已过期，正在刷新…");
                sh.want_pair.store(true, Ordering::Relaxed);
            } else {
                sh.set_state(3, &format!("等待手机失败: {e}"));
            }
        }
    }
}

// ---------------- WebSocket 长连接 ----------------

pub fn ws_connect(ip: &str, token: &str) -> Result<StreamOwned<ClientConnection, TcpStream>, String> {
    let addr = resolve(ip, 10380)?;
    let mut io = tls(ip, addr, Duration::from_secs(6))?;
    let req = format!(
        "GET /ws/heart-beat HTTP/1.1\r\nHost: {ip}:10380\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: v1.hc.vivo.com.cn, {token}\r\n\r\n"
    );
    io.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let _ = io.flush();

    let mut head = Vec::new();
    let mut one = [0u8; 1];
    loop {
        match io.read(&mut one) {
            Ok(0) => return Err("握手时被关闭".into()),
            Ok(_) => {
                head.push(one[0]);
                if head.len() >= 4 && &head[head.len() - 4..] == b"\r\n\r\n" {
                    break;
                }
                if head.len() > 8192 {
                    return Err("响应头过长".into());
                }
            }
            Err(e) => return Err(format!("握手读失败: {e}")),
        }
    }
    let first = String::from_utf8_lossy(&head)
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    if !first.contains("101") {
        return Err(format!("未升级为 WebSocket: {first}"));
    }
    Ok(io)
}

/// 官方常量：PC 侧 relay 监听 8904；手机侧对应 8903。
pub static RELAY_BIND: AtomicU16 = AtomicU16::new(0);
/// 8904 上现在有没有手机挂着。有才算 relay 连上，这时才能告诉手机 1
pub static RELAY_LIVE: AtomicBool = AtomicBool::new(false);
/// 本次会话手机下发的链路密钥（SHADOW_LIKE 里的 key/iv），relay 载荷用它加密
pub static SESS_KEY: Mutex<Option<(String, String)>> = Mutex::new(None);
/// 上一次报给手机的 relay 状态，变了才重报，别每轮回一次
pub static RELAY_TOLD: AtomicBool = AtomicBool::new(false);
/// PC 侧链路密钥，报给手机用的那一套；进程内生成一次就固定
static PC_KEY_PAIR: Mutex<Option<(String, String)>> = Mutex::new(None);
/// 8904 包头里的源/目标设备号（各 6 位），发心跳包要用
pub static PC_DEVID: Mutex<Option<String>> = Mutex::new(None);
pub static PHONE_DEVID: Mutex<Option<String>> = Mutex::new(None);

// ---------------- 本地 IPC 中枢（顶替官方 pcsuite 的 9199） ----------------
//
// 官方 relay 和 vdfsServer 都不是独立服务：它们启动后以 IPC 客户端身份连
// 127.0.0.1:9199，注册名是 <service>$-$<hashId>，然后等服务端把会话密钥
// (on_startup_paraments) 和设备信息 (on_mobile_device_connected) 推下来。
// 这两个组件必须在场，图片剪贴板才成立（手机拉图连的是 5679）。
// 官方 9199 是单向的：只许服务端推，客户端之间互发一律丢弃，
// 所以想让它们在 pcsuite 不跑的情况下工作，只能由我们当这个服务端。


/// 8904 的心跳：8 字节大端总长 + 30 字节包头，business=101，载荷为空
fn relay_heartbeat(src: &str, dst: &str) -> Vec<u8> {
    let mut p = vec![0u8; 38];
    p[0..8].copy_from_slice(&30u64.to_be_bytes());
    p[8] = 1;
    for (i, b) in src.as_bytes().iter().take(6).enumerate() {
        p[9 + i] = *b;
    }
    for (i, b) in dst.as_bytes().iter().take(6).enumerate() {
        p[15 + i] = *b;
    }
    p[21] = 101;
    p
}

/// 8904 的通用包：8 字节大端总长 + 30 字节包头 + 载荷
/// 包头：ver(1) src(6) dst(6) business(1) mark(4) msgId(8) len(4)
fn relay_pkt(src: &str, dst: &str, business: u8, mark: &[u8; 4], msg: &[u8; 8], payload: &[u8]) -> Vec<u8> {
    let total = 30 + payload.len();
    let mut p = vec![0u8; 8 + total];
    p[0..8].copy_from_slice(&(total as u64).to_be_bytes());
    p[8] = 1;
    for (i, b) in src.as_bytes().iter().take(6).enumerate() {
        p[9 + i] = *b;
    }
    for (i, b) in dst.as_bytes().iter().take(6).enumerate() {
        p[15 + i] = *b;
    }
    p[21] = business;
    p[22..26].copy_from_slice(mark);
    p[26..34].copy_from_slice(msg);
    p[34..38].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    p[38..].copy_from_slice(payload);
    p
}

/// business=2 的载荷是按 SHADOW_LIKE 下发的 key/iv 加密的。
/// key 是 32 字符，先按 AES-256 解；不行再取前 16 字节按 AES-128 解。
/// 载荷前面偶尔带几字节小头，0/4/8/16 四个起点都试一遍，取第一段像文本的。
fn relay_clip_text(payload: &[u8]) -> Option<String> {
    let (k, iv) = SESS_KEY.lock().unwrap().clone()?;
    let ivb = iv.as_bytes();
    if ivb.len() != 16 {
        log("[relay] 会话 iv 长度不对，跳过解密");
        return None;
    }
    let kb = k.as_bytes().to_vec();
    let sanity = |s: &str| {
        let total = s.chars().count();
        if total == 0 {
            return false;
        }
        let good = s
            .chars()
            .filter(|c| c.is_ascii_graphic() || *c == ' ' || !c.is_ascii())
            .count();
        good * 100 / total >= 85
    };
    for off in [0usize, 4, 8, 16] {
        if payload.len() <= off {
            continue;
        }
        let body = &payload[off..];
        if body.len() % 16 != 0 {
            continue;
        }
        for alg in 0..2 {
            let pt = if alg == 0 {
                if kb.len() != 32 {
                    continue;
                }
                cbc::Decryptor::<aes::Aes256>::new_from_slices(&kb, ivb)
                    .ok()
                    .and_then(|d| d.decrypt_padded_vec_mut::<Pkcs7>(body).ok())
            } else {
                cbc::Decryptor::<aes::Aes128>::new_from_slices(&kb[..16], ivb)
                    .ok()
                    .and_then(|d| d.decrypt_padded_vec_mut::<Pkcs7>(body).ok())
            };
            if let Some(pt) = pt {
                let s = String::from_utf8_lossy(&pt).to_string();
                let name = if alg == 0 { "AES-256" } else { "AES-128" };
                log(&format!(
                    "[relay] business=2 {name} off={off} 解出 {} 字节: {}",
                    s.len(),
                    s.chars().take(60).collect::<String>()
                ));
                if sanity(&s) {
                    return Some(s);
                }
            }
        }
    }
    log("[relay] business=2 解密失败（key/iv 或载荷结构对不上）");
    None
}

fn spawn_relay_probe() {
    // 8904 一挂上，手机侧就把剪贴板切成 relay 上的加密 business=2；
    // 那条链子的加密解不开。0.1.29 以来手机→电脑一直走 10380 的明文
    // CLIPBOARD_TEXT，所以这里故意不监听、也不向手机报 relay 端口，
    // 让手机继续用明文那条路。
    RELAY_BIND.store(0, Ordering::Relaxed);
    log("[relay] 不监听 8904：剪贴板走 10380 明文通道");
}


fn relay_pump(mut from: std::net::TcpStream, mut to: std::net::TcpStream, path: std::path::PathBuf) {
    let mut f = std::fs::File::create(&path).ok();
    let mut buf = [0u8; 16384];
    loop {
        match from.read(&mut buf) {
            Ok(0) => break,
            Err(_) => break,
            Ok(n) => {
                if let Some(h) = f.as_mut() {
                    let _ = h.write_all(&buf[..n]);
                }
                if to.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
        }
    }
    let _ = to.shutdown(std::net::Shutdown::Both);
}

fn spawn_ws_probe(slot: &'static AtomicU16, port: u16, tag: &'static str, fwd: Option<u16>) {
    std::thread::spawn(move || {
        let listen = match std::net::TcpListener::bind(("0.0.0.0", port)) {
            Ok(l) => l,
            Err(e) => {
                // 端口被占（官方 relay 在跑时就是这样），照样把这个端口号报给手机，
                // 让手机连到那边去，我们只看它发什么
                slot.store(port, Ordering::Relaxed);
                if tag == "relay" {
                    // 外面有 relay 在听，对手机来说这条路是通的
                    RELAY_LIVE.store(true, Ordering::Relaxed);
                }
                log(&format!("[{tag}] 绑定 {port} 失败: {e}，仍按 {port} 上报"));
                return;
            }
        };
        slot.store(port, Ordering::Relaxed);
        log(&format!("[{tag}] 监听 {port}"));
        if tag == "relay" {
            // 自己能听 8904，就说明这条通道是通的，得对手机报 1，否则它不往这儿连
            RELAY_LIVE.store(true, Ordering::Relaxed);
        }
        for conn in listen.incoming() {
            let Ok(mut s) = conn else { continue };
            let peer = s.peer_addr().map(|a| a.to_string()).unwrap_or_default();
            log(&format!("[{tag}] 连接来自 {peer}"));
            if tag == "relay" {
                // 抓包文件只留本次会话的，别和上一次的混在一起
                if let Ok(exe) = std::env::current_exe() {
                    if let Some(dir) = exe.parent() {
                        let _ = std::fs::File::create(dir.join("relay_capture.bin"));
                    }
                }
                match SESS_KEY.lock().unwrap().as_ref() {
                    Some((k, i)) => log(&format!("[{tag}] 本次会话密钥 key={k} iv={i}")),
                    None => log(&format!("[{tag}] 还没收到手机下发的会话密钥")),
                }
            }
            if tag == "relay" {
                // 手机挂上来了，这时候才能对手机说 relay 已连接
                RELAY_LIVE.store(true, Ordering::Relaxed);
            }
            // 8906 上有官方 relay 就整条转过去，顺手把上下行原始字节留一份
            if let Some(fp) = fwd {
                if let Ok(up) = std::net::TcpStream::connect(("127.0.0.1", fp)) {
                    log(&format!("[{tag}] {fp} 有 relay，桥接并记录"));
                    let _ = s.set_nodelay(true);
                    let _ = up.set_nodelay(true);
                    let base = std::env::current_exe()
                        .ok()
                        .and_then(|e| e.parent().map(|d| d.to_path_buf()))
                        .unwrap_or_else(|| std::path::PathBuf::from("."));
                    let (s2, up2) = match (s.try_clone(), up.try_clone()) {
                        (Ok(a), Ok(b)) => (a, b),
                        _ => return,
                    };
                    let path_up = base.join("relay_up.bin");
                    let path_down = base.join("relay_down.bin");
                    let down = std::thread::spawn(move || {
                        relay_pump(up2, s2, path_down);
                    });
                    relay_pump(s, up, path_up);
                    let _ = down.join();
                    log(&format!("[{tag}] 桥接断开"));
                    continue;
                }
                log(&format!("[{tag}] {fp} 没 relay，只记录"));
            }
            if tag == "relay" {
                // 只读不回的话手机认为这条路是死的，复制时就不往这儿发了。
                // 按官方节奏给它灌 business=101 空包，让它认这条通道。
                let src = PC_DEVID.lock().unwrap().clone().unwrap_or_default();
                let dst = PHONE_DEVID.lock().unwrap().clone().unwrap_or_default();
                if let Ok(mut w) = s.try_clone() {
                    std::thread::spawn(move || loop {
                        if w.write_all(&relay_heartbeat(&src, &dst)).is_err() {
                            break;
                        }
                        std::thread::sleep(Duration::from_secs(5));
                    });
                }
            }
            std::thread::spawn(move || {
                // 这条连接一断，relay 就算掉线，得让手机知道
                struct Off(bool);
                impl Drop for Off {
                    fn drop(&mut self) {
                        if self.0 {
                            RELAY_LIVE.store(false, Ordering::Relaxed);
                        }
                    }
                }
                let _off = Off(tag == "relay");
                // 官方 relay 的线上格式：TCP 上直接跑「30 字节包头 + 载荷」，
                // 包里带 ver / business / 长度。这里把原始字节全记下来，按包头切包
                let _ = s.set_read_timeout(Some(Duration::from_millis(1500)));
                let mut buf: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 16384];
                let mut total = 0usize;
                loop {
                    match s.read(&mut chunk) {
                        Ok(0) => {
                            log(&format!("[{tag}] 对端关闭，共收 {total}B"));
                            return;
                        }
                        Ok(n) => {
                            total += n;
                            let show = n.min(64);
                            let hex: String = chunk[..show]
                                .iter()
                                .map(|b| format!("{b:02x}"))
                                .collect::<Vec<_>>()
                                .join(" ");
                            let txt: String = chunk[..n.min(300)]
                                .iter()
                                .map(|&b| if (32..127).contains(&b) { b as char } else { '.' })
                                .collect();
                            log(&format!("[{tag}] <- {n}B 累计{total} hex={hex} text={txt}"));
                            if tag == "relay" {
                                // 每收到一个包就立刻回一个心跳，让手机确认这条路是活的
                                let psrc = PC_DEVID.lock().unwrap().clone().unwrap_or_default();
                                let pdst = PHONE_DEVID.lock().unwrap().clone().unwrap_or_default();
                                let _ = s.write_all(&relay_heartbeat(&psrc, &pdst));
                            }
                            buf.extend_from_slice(&chunk[..n]);
                            // 流格式：[8 字节大端总长][30 字节包头][载荷]
                            // 包头：ver(1) src(6) dst(6) business(1) mark(4) msgId(8) len(4)
                            // 载荷是 AES 密文，整包落盘留着离线解密
                            while buf.len() >= 8 {
                                let total_len = u64::from_be_bytes([
                                    buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
                                ]) as usize;
                                if total_len == 0 || total_len > 32 * 1024 * 1024 {
                                    log(&format!("[{tag}] 长度字段离谱({total_len})，丢缓冲"));
                                    buf.clear();
                                    break;
                                }
                                if buf.len() < 8 + total_len {
                                    break;
                                }
                                let pkt = buf[8..8 + total_len].to_vec();
                                if pkt.len() >= 30 {
                                    let ver = pkt[0];
                                    let src = String::from_utf8_lossy(&pkt[1..7]).to_string();
                                    let dst = String::from_utf8_lossy(&pkt[7..13]).to_string();
                                    let business = pkt[13];
                                    let nlen =
                                        u32::from_be_bytes([pkt[26], pkt[27], pkt[28], pkt[29]]) as usize;
                                    log(&format!(
                                        "[{tag}] 包 ver={ver} {src}->{dst} business={business} len={nlen} 实收{}",
                                        pkt.len() - 30
                                    ));
                                    // 通道握手：手机连上后先发 business=100（它的设备信息），
                                    // PC 侧要回自己的 hello（39 字节 JSON），手机收到才把剪贴板监听打开
                                    if business == 100 && !HELLO_SENT.load(Ordering::Relaxed) {
                                        let psrc =
                                            PC_DEVID.lock().unwrap().clone().unwrap_or_default();
                                        let pdst =
                                            PHONE_DEVID.lock().unwrap().clone().unwrap_or_default();
                                        let mark = [0u8; 4];
                                        let mut msg = [0u8; 8];
                                        msg.copy_from_slice(&pkt[18..26]);
                                        let hello = br#"{"command":1,"anywhereSwitch":false,"clipboardSwitch":true}"#;
                                        for i in 0..2 {
                                            let f =
                                                relay_pkt(&psrc, &pdst, 100, &mark, &msg, hello);
                                            match s.write_all(&f) {
                                                Ok(_) => log(&format!(
                                                    "[relay] 已发 business=100 hello 第{}条 {}B",
                                                    i + 1,
                                                    hello.len()
                                                )),
                                                Err(e) => {
                                                    log(&format!("[relay] 发 hello 失败: {e}"))
                                                }
                                            }
                                        }
                                        HELLO_SENT.store(true, Ordering::Relaxed);
                                    }
                                    // 剪贴板：手机把文本推到 business=2，载荷按会话密钥加密
                                    if business == 2 && pkt.len() > 30 {
                                        if let Some(t) = relay_clip_text(&pkt[30..]) {
                                            relay_take_clip(t);
                                        }
                                    }
                                    if let Ok(exe) = std::env::current_exe() {
                                        if let Some(dir) = exe.parent() {
                                            if let Ok(mut fh) = std::fs::OpenOptions::new()
                                                .create(true)
                                                .append(true)
                                                .open(dir.join("relay_capture.bin"))
                                            {
                                                let _ = fh.write_all(&pkt);
                                            }
                                        }
                                    }
                                }
                                buf.drain(..8 + total_len);
                            }
                        }
                        Err(e) if is_would_block(&e) => continue,
                        Err(_) => return,
                    }
                }            });
        }
    });
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut msg = data.to_vec();
    let bits = (data.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[i * 4], chunk[i * 4 + 1], chunk[i * 4 + 2], chunk[i * 4 + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for i in 0..80 {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let tmp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(w[i]);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for i in 0..5 {
        out[i * 4..i * 4 + 4].copy_from_slice(&h[i].to_be_bytes());
    }
    out
}

fn b64(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in data.chunks(3) {
        let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        s.push(T[(n >> 18) as usize & 63] as char);
        s.push(T[(n >> 12) as usize & 63] as char);
        s.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        s.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    s
}

fn ws_accept(key: &str) -> String {
    let mut d = key.as_bytes().to_vec();
    d.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    b64(&sha1(&d))
}

enum Frame {
    More,
    Data(u8, Vec<u8>),
    Close(u16, String),
}

/// 从缓冲区里切出一整帧，切不下来就说明还没收全。
/// 用缓冲解析是为了让读超时不会把帧边界读歪。
fn parse_frame(buf: &mut Vec<u8>) -> Frame {
    if buf.len() < 2 {
        return Frame::More;
    }
    let op = buf[0] & 0x0f;
    let masked = buf[1] & 0x80 != 0;
    let mut len = (buf[1] & 0x7f) as usize;
    let mut pos = 2;
    if len == 126 {
        if buf.len() < pos + 2 {
            return Frame::More;
        }
        len = u16::from_be_bytes([buf[pos], buf[pos + 1]]) as usize;
        pos += 2;
    } else if len == 127 {
        if buf.len() < pos + 8 {
            return Frame::More;
        }
        let mut b = [0u8; 8];
        b.copy_from_slice(&buf[pos..pos + 8]);
        len = u64::from_be_bytes(b).min(16 * 1024 * 1024) as usize;
        pos += 8;
    }
    let mut mask = [0u8; 4];
    if masked {
        if buf.len() < pos + 4 {
            return Frame::More;
        }
        mask.copy_from_slice(&buf[pos..pos + 4]);
        pos += 4;
    }
    if buf.len() < pos + len {
        return Frame::More;
    }
    let mut payload = buf[pos..pos + len].to_vec();
    buf.drain(..pos + len);
    if masked {
        for i in 0..payload.len() {
            payload[i] ^= mask[i % 4];
        }
    }
    if op == 0x8 {
        let code = if payload.len() >= 2 {
            u16::from_be_bytes([payload[0], payload[1]])
        } else {
            0
        };
        let reason = String::from_utf8_lossy(&payload[2.min(payload.len())..]).to_string();
        return Frame::Close(code, reason);
    }
    Frame::Data(op, payload)
}

fn is_would_block(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted
    )
}

fn write_frame<S: Write>(io: &mut S, opcode: u8, payload: &[u8]) -> Result<(), String> {
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push(0x80 | opcode);
    let len = payload.len();
    if len < 126 {
        out.push(0x80 | len as u8);
    } else if len < 65536 {
        out.push(0x80 | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    let mask = [0x37u8, 0xfa, 0x21, 0x3d];
    out.extend_from_slice(&mask);
    for (i, b) in payload.iter().enumerate() {
        out.push(b ^ mask[i % 4]);
    }
    io.write_all(&out).map_err(|e| e.to_string())
}

/// 官方客户端每 5 秒发一次这个，手机靠它判断电脑还活着
const HEARTBEAT: &str = "{\"state\":\"normal\"}";
const HB_INTERVAL: Duration = Duration::from_secs(5);

/// 挂着连接不放，直到出错为止
fn ws_keepalive(sh: &Arc<Shared>, mut io: StreamOwned<ClientConnection, TcpStream>) {
    let _ = io.sock.set_read_timeout(Some(Duration::from_millis(500)));
    let mut buf: Vec<u8> = Vec::new();
    let mut last_hb = std::time::Instant::now() - HB_INTERVAL;
    let mut last_relay_say = std::time::Instant::now() - Duration::from_secs(60);

    loop {
        if sh.stop.load(Ordering::Relaxed) || sh.want_drop.load(Ordering::Relaxed) {
            let _ = write_frame(&mut io, 0x8, &[0x03, 0xe8]);
            let _ = io.flush();
            return;
        }

        if last_hb.elapsed() >= HB_INTERVAL {
            if write_frame(&mut io, 0x1, HEARTBEAT.as_bytes()).is_err() {
                log("[ws] 心跳写入失败，连接已断");
                return;
            }
            let _ = io.flush();
            last_hb = std::time::Instant::now();
        }

        // relay（8904）上是不是挂着手机，有变化就告诉手机一声。
        // 发 0 的时候手机认为接力通道没起来，图片剪贴板不会推到这条通道上。
        // 手机那边对这条状态有时效，没变化也隔一会儿重报一次
        let live = RELAY_LIVE.load(Ordering::Relaxed);
        let stale = last_relay_say.elapsed() >= Duration::from_secs(15);
        if live != RELAY_TOLD.load(Ordering::Relaxed) || (live && stale) {
            RELAY_TOLD.store(live, Ordering::Relaxed);
            last_relay_say = std::time::Instant::now();
            if let Ok(mut q) = sh.outbox.lock() {
                q.push(if live {
                    "RELAY_CONNECT_STATUS:1".to_string()
                } else {
                    "RELAY_CONNECT_STATUS:0".to_string()
                });
            }
        }

        // 把别的线程想发给手机的消息发出去（比如接收完成回执）
        let pending: Vec<String> = {
            let mut q = sh.outbox.lock().unwrap();
            if q.is_empty() {
                Vec::new()
            } else {
                std::mem::take(&mut *q)
            }
        };
        for m in pending {
            log(&format!("[ws] -> {}", m.chars().take(300).collect::<String>()));
            if write_frame(&mut io, 0x1, m.as_bytes()).is_err() {
                log("[ws] 发送失败，连接已断");
                return;
            }
            let _ = io.flush();
        }

        let mut tmp = [0u8; 8192];
        match io.read(&mut tmp) {
            Ok(0) => {
                log("[ws] 手机关闭了连接(EOF)");
                return;
            }
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(e) if is_would_block(&e) => continue,
            Err(e) => {
                log(&format!("[ws] 读取出错: {e}"));
                return;
            }
        }

        loop {
            match parse_frame(&mut buf) {
                Frame::More => break,
                Frame::Close(code, reason) => {
                    log(&format!("[ws] 收到关闭帧 code={code} reason={reason}"));
                    return;
                }
                Frame::Data(op, payload) => match op {
                    0x9 => {
                        if write_frame(&mut io, 0xA, &payload).is_err() {
                            return;
                        }
                        let _ = io.flush();
                    }
                    0x2 => {
                        // 二进制帧：手机推的文件/图片类接力走这里，先看清它发了什么
                        let take = if payload.len() <= 512 { payload.len() } else { 256 };
                        let head: Vec<String> = payload
                            .iter()
                            .take(take)
                            .map(|b| format!("{b:02x}"))
                            .collect();
                        log(&format!(
                            "[ws] <- 二进制帧 {} 字节 hex={}",
                            payload.len(),
                            head.join(" ")
                        ));
                        // 免确认要的 masterKey 有可能藏在这里，出现就整帧落盘
                        let ascii = String::from_utf8_lossy(&payload);
                        if ascii.contains("masterKey") || ascii.contains("master_key") {
                            log(&format!("[ws] !! 二进制帧里出现 masterKey：{ascii}"));
                        }
                    }
                    0x1 => {
                        let text = String::from_utf8_lossy(&payload).to_string();
                        let brief: String = text.chars().take(2000).collect();
                        log_ws_text(&brief);
                        if text.contains("masterKey") || text.contains("master_key") {
                            log(&format!("[ws] !! 文本帧里出现 masterKey（{} 字节）：{text}", text.len()));
                        }
                        // 手机在 SHADOW_LIKE 里下发本次会话的链路密钥，relay 载荷就靠它解密。
                        // 存下来，8904 收到包时才能对上号（每连一次都会变）
                        if let Some(rest) = text.split_once("SHADOW_LIKE:").map(|x| x.1) {
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(rest.trim()) {
                                let kv = v
                                    .get("data")
                                    .and_then(|d| d.get("mobileDeviceInfo"))
                                    .and_then(|m| {
                                        let k = m.get("key").and_then(|x| x.as_str())?;
                                        let i = m.get("iv").and_then(|x| x.as_str())?;
                                        Some((k.to_string(), i.to_string()))
                                    });
                                if let Some(kv) = kv {
                                    log(&format!("[ws] 会话密钥 key={} iv={}", kv.0, kv.1));
                                    *SESS_KEY.lock().unwrap() = Some(kv);
                                }
                                let mid = v
                                    .get("data")
                                    .and_then(|d| d.get("mobileDeviceInfo"))
                                    .and_then(|m| m.get("mobileDeviceId"))
                                    .and_then(|x| x.as_str())
                                    .map(String::from);
                                if let Some(mid) = mid {
                                    *PHONE_DEVID.lock().unwrap() = Some(mid);
                                }
                            }
                        }
                        if text.contains("UPDATE_DEVICE_INFO") {
                            let name = serde_json::from_str::<serde_json::Value>(
                                text.split_once("UPDATE_DEVICE_INFO:")
                                    .map(|x| x.1)
                                    .unwrap_or("{}"),
                            )
                            .ok()
                            .and_then(|v| {
                                v.get("mobileDeviceId")
                                    .and_then(|x| x.as_str())
                                    .map(String::from)
                            });
                            if let Some(n) = name {
                                if !n.is_empty() {
                                    *sh.phone_name.lock().unwrap() = n;
                                }
                            }
                        }
                        if text.contains("FILE_TRANS_TAG") || text.contains("SHARE_TRANS_FILE") {
                            let items = parse_incoming(&text);
                            log(&format!("[ws] 识别到手机分享 {} 个文件", items.len()));
                            if !items.is_empty() {
                                spawn_pull(sh, items);
                            }
                        }
                        // 手机回报各接力能力在这台电脑上开没开，界面上的「已接入」以此为准
                        if let Some(rest) = text.strip_prefix("FunctionSupported:") {
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(rest.trim()) {
                                let on = |key: &str| {
                                    v.get(key)
                                        .and_then(|x| x.get("pc_enable_switch"))
                                        .and_then(|x| x.as_bool())
                                        .unwrap_or(false)
                                };
                                sh.feat_clip.store(on("supper_clipboard"), Ordering::Relaxed);
                                sh.feat_brower.store(on("browser_relay"), Ordering::Relaxed);
                            }
                        }
                        // 剪贴板接力：手机复制了文字就推这一条过来。
                        // 这里只归剪贴板，不动「浏览器链接」那一行——链接接力只认自带浏览器推的 browser: 帧
                        if let Some(rest) = text.strip_prefix("CLIPBOARD_TEXT:") {
                            // 官方发过来的是 {"msgId":..,"currentShard":1,"total":1,"shardValue":".."}，
                            // 也有手机直接推纯文本的情况，两种都收
                            let raw = rest.trim();
                            let t = if raw.starts_with('{') {
                                serde_json::from_str::<serde_json::Value>(raw)
                                    .ok()
                                    .and_then(|v| {
                                        v.get("shardValue")
                                            .and_then(|x| x.as_str())
                                            .map(String::from)
                                    })
                                    .unwrap_or_default()
                            } else {
                                raw.to_string()
                            };
                            if !t.is_empty() {
                                // 自己刚推过去的内容，手机那边会回显一条一模一样的，
                                // 这种直接丢掉：不然会再写一遍剪贴板、再记一条历史、再弹一条提示
                                let echoed = sh
                                    .clip_echo
                                    .lock()
                                    .map(|e| clip_same(&e, &t))
                                    .unwrap_or(false);
                                if echoed {
                                    log("[relay] 手机回显同一段内容，忽略");
                                } else {
                                log(&format!("[relay] 手机剪贴板 {} 字", t.chars().count()));
                                set_clipboard(&t);
                                // 记下来，电脑那边盯着剪贴板的线程就不会把这条又推回去
                                if let Ok(mut echo) = sh.clip_echo.lock() {
                                    *echo = t.clone();
                                }
                                let brief: String = t.chars().take(80).collect();
                                *sh.last_clip.lock().unwrap() = brief.clone();
                                push_hist(sh, 0, 0, brief, t.clone(), String::new());
                                sh.relay_clip.store(true, Ordering::Relaxed);
                                say(sh, "手机复制的内容已放进剪贴板", 1);
                                }
                            }
                        }
                        // 浏览器链接接力：手机那边从别的 App 点开链接才会推过来。
                        // 这里不自己开浏览器，先弹一条通知，由用户决定点不点「打开」
                        if let Some(rest) = text.strip_prefix("browser:") {
                            let url = serde_json::from_str::<serde_json::Value>(rest.trim())
                                .ok()
                                .and_then(|v| {
                                    v.get("url").and_then(|u| u.as_str()).map(String::from)
                                })
                                .unwrap_or_default();
                            if !url.is_empty() {
                                log(&format!("[relay] 收到链接，等用户确认：{}", url));
                                *sh.last_link.lock().unwrap() = url.clone();
                                push_hist(sh, 1, 0, url.chars().take(60).collect(), url.clone(), url.clone());
                                *sh.popup.lock().unwrap() = Some(Relay {
                                    kind: 0,
                                    title: "来自手机链接".into(),
                                    body: url.clone(),
                                    payload: url,
                                    icon: String::new(),
                                });
                            }
                        }
                        // 验证码接力：手机收到短信就推过来，字段是 smsCode / smsSign
                        if let Some(rest) = text.strip_prefix("NOTIFY_RECEIVED_SMS_CODE:") {
                            if sh.on_code.load(Ordering::Relaxed) {
                                let v = serde_json::from_str::<serde_json::Value>(rest.trim())
                                    .unwrap_or_else(|_| serde_json::json!({}));
                                let get = |k: &str| {
                                    v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string()
                                };
                                let sign = {
                                    let s = get("smsSign");
                                    if s.is_empty() { get("title") } else { s }
                                };
                                let mut code = get("smsCode");
                                if code.is_empty() {
                                    // 有的机型只给整条短信内容，从里面挑出一串 4-8 位数字
                                    let body = {
                                        let b = get("content");
                                        if b.is_empty() { get("smsContent") } else { b }
                                    };
                                    code = pick_code(&body).unwrap_or_default();
                                }
                                if !code.is_empty() {
                                    log(&format!("[relay] 验证码 {code}（{sign}）"));
                                    if let Ok(mut lc) = sh.last_code.lock() {
                                        *lc = (code.clone(), sign.clone());
                                    }
                                    let brief = if sign.is_empty() {
                                        code.clone()
                                    } else {
                                        format!("{sign} {code}")
                                    };
                                    push_hist(sh, 2, 0, brief.clone(), code.clone(), code.clone());
                                    *sh.popup.lock().unwrap() = Some(Relay {
                                        kind: 2,
                                        title: "来自手机验证码".into(),
                                        body: brief,
                                        payload: code,
                                        icon: String::new(),
                                    });
                                } else {
                                    log("[relay] 验证码帧里没取到数字，忽略");
                                }
                            }
                        }
                        // 通知接力：手机上的通知原样推过来，标题 + 内容弹一条
                        if let Some(rest) = text.strip_prefix("NOTIFY_CLIENT_RECEIVED_NOTIFICATION:") {
                            if sh.on_notify.load(Ordering::Relaxed) {
                                let v = serde_json::from_str::<serde_json::Value>(rest.trim())
                                    .unwrap_or_else(|_| serde_json::json!({}));
                                let get = |k: &str| {
                                    v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string()
                                };
                                let mut app_name = get("appName");
                                if app_name.is_empty() {
                                    app_name = get("packageName");
                                }
                                let title = get("title");
                                let content = get("content");
                                // 官方这里有一道去重：通知内容里正好含刚才那条验证码就丢掉
                                let same = {
                                    let lc = sh.last_code.lock().unwrap();
                                    (!lc.0.is_empty() && content.contains(&lc.0))
                                        || (!lc.1.is_empty() && title.contains(&lc.1))
                                };
                                if same {
                                    log("[relay] 这条通知就是刚才的验证码，忽略");
                                } else if !title.is_empty() || !content.is_empty() {
                                    let brief = if title.is_empty() {
                                        content.chars().take(60).collect::<String>()
                                    } else if content.is_empty() {
                                        title.chars().take(60).collect::<String>()
                                    } else {
                                        format!(
                                            "{}：{}",
                                            title.chars().take(24).collect::<String>(),
                                            content.chars().take(30).collect::<String>()
                                        )
                                    };
                                    log(&format!("[relay] 通知 {app_name} / {brief}"));
                                    // 复制这一条时给完整信息，显示仍然是短摘要
                                    let full = match (title.is_empty(), content.is_empty()) {
                                        (true, _) => content.clone(),
                                        (false, true) => title.clone(),
                                        _ => format!("{title}：{content}"),
                                    };
                                    push_hist(sh, 3, 0, brief.clone(), full, String::new());
                                    // 手机上这条通知左边那张图（群就是群头像）现取一次，
                                    // 取到了通知才发出去——跟官方一样一次到位，不做先弹后补
                                    let icon = notify_icon(sh, &get("packageName"), &title);
                                    *sh.popup.lock().unwrap() = Some(Relay {
                                        kind: 3,
                                        title: if app_name.is_empty() {
                                            "手机通知".into()
                                        } else {
                                            format!("手机通知 · {app_name}")
                                        },
                                        body: brief,
                                        payload: String::new(),
                                        icon,
                                    });
                                }
                            }
                        }
                        // 图片接力：手机截屏/拍照后推一条 picture:，里面是手机上的路径，
                        // 图片本身要照官方那样走 https 再取一次
                        if let Some(rest) = text.strip_prefix("picture:") {
                            if sh.on_pic.load(Ordering::Relaxed) {
                                let v = serde_json::from_str::<serde_json::Value>(rest.trim())
                                    .unwrap_or_else(|_| serde_json::json!({}));
                                let path = v
                                    .get("path")
                                    .and_then(|x| x.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                if !path.is_empty() {
                                    log(&format!("[relay] 收到图片 {path}"));
                                    spawn_pic(Arc::clone(sh), path);
                                }
                            }
                        }
                        if text.contains("state") && text.contains("normal") {
                            let mut g = sh.st.lock().unwrap();
                            if g.phase != 2 {
                                g.phase = 2;
                                g.msg = "已连接".into();
                            }
                        }
                    }
                    // 二进制帧先只记下来：图片剪贴板这类内容如果走这条路，得先看清它长什么样
                    0x2 => {
                        let head: Vec<String> = payload
                            .iter()
                            .take(96)
                            .map(|b| format!("{b:02x}"))
                            .collect();
                        let as_text: String = payload
                            .iter()
                            .take(160)
                            .map(|&b| {
                                if (32..127).contains(&b) {
                                    b as char
                                } else {
                                    '.'
                                }
                            })
                            .collect();
                        log(&format!(
                            "[ws] <- bin len={} head={} text={as_text}",
                            payload.len(),
                            head.join(" ")
                        ));
                    }
                    _ => {}
                },
            }
        }
    }
}

/// 本地时间 YYYY-MM-DD HH:MM:SS，接力记录的抬头用
fn now_stamp() -> String {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    unsafe {
        let mut t: SYSTEMTIME = std::mem::zeroed();
        GetLocalTime(&mut t);
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
        )
    }
}

/// 记一条接力历史（最新在最前）。全部记录都留着，并且落盘，重开还能看到
fn push_hist(sh: &Arc<Shared>, kind: u8, dir: u8, text: String, full: String, url: String) {
    let mut h = sh.hist.lock().unwrap();
    h.insert(
        0,
        Hist {
            t: now_stamp(),
            kind,
            dir,
            text,
            full,
            url,
        },
    );
    save_hist(&h);
}

/// 清空接力记录（连盘上那份也一起清）
pub fn clear_hist(sh: &Shared) {
    match sh.hist.lock() {
        Ok(mut h) => {
            h.clear();
            save_hist(&h);
        }
        Err(_) => {}
    }
}

/// 图片接力缓存里现在有几张（清空前给用户报个数）
pub fn pic_cache_count() -> usize {
    let dir = data_dir().join("图片接力缓存");
    std::fs::read_dir(&dir)
        .map(|rd| rd.flatten().filter(|e| e.path().is_file()).count())
        .unwrap_or(0)
}

/// 清空图片接力缓存目录里的文件（目录本身留着，下次收到图片还要往里放）
pub fn clear_pic_cache() -> usize {
    let dir = data_dir().join("图片接力缓存");
    let mut n = 0usize;
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_file() && std::fs::remove_file(&p).is_ok() {
                n += 1;
            }
        }
    }
    n
}

/// 历史落在程序目录下的 relay_history.json，和 config.json 放一起
/// 从一整条短信里挑验证码：连着的 4-8 位数字，跳过日期、金额这类明显不是的
fn pick_code(body: &str) -> Option<String> {
    let cs: Vec<char> = body.chars().collect();
    let mut best: Option<String> = None;
    let mut i = 0usize;
    while i < cs.len() {
        if cs[i].is_ascii_digit() {
            let st = i;
            while i < cs.len() && cs[i].is_ascii_digit() {
                i += 1;
            }
            let run: String = cs[st..i].iter().collect();
            // 前后紧挨着字母或符号的（如 20:31、¥1999）不算
            let prev = if st > 0 { Some(cs[st - 1]) } else { None };
            let next = if i < cs.len() { Some(cs[i]) } else { None };
            let bare = !matches!(prev, Some(':') | Some('¥') | Some('$') | Some('.'))
                && !matches!(next, Some(':') | Some('元') | Some('.'));
            if bare && (4..=8).contains(&run.len()) {
                // 优先 6 位：国内验证码基本都是 6 位
                if run.len() == 6 {
                    return Some(run);
                }
                if best.is_none() {
                    best = Some(run);
                }
            }
        } else {
            i += 1;
        }
    }
    best
}

/// 图片接力：手机推来的是它那边的路径，图片本身照官方那样走 https 再取一次。
/// 取回来先放程序目录下的缓存里，不直接塞接收目录 —— 存不存、存哪，由用户在通知上决定
fn spawn_pic(sh: Arc<Shared>, path: String) {
    std::thread::spawn(move || {
        let name = path.rsplit('/').next().unwrap_or("picture.jpg").to_string();
        match fetch_pic(&sh, &path) {
            Ok(data) => {
                let dir = pic_cache_dir();
                if std::fs::create_dir_all(&dir).is_err() {
                    log("[relay] 建图片缓存目录失败");
                    return;
                }
                let mut target = dir.join(safe_name(&name, 0));
                let mut n = 1;
                while target.exists() {
                    let stem = name
                        .rsplit_once('.')
                        .map(|(a, b)| (a.to_string(), format!(".{b}")))
                        .unwrap_or((name.clone(), String::new()));
                    target = dir.join(format!("{}({n}){}", stem.0, stem.1));
                    n += 1;
                }
                if std::fs::write(&target, &data).is_err() {
                    log("[relay] 图片写缓存失败");
                    return;
                }
                let staged = target.display().to_string();
                // 列表里只报「手机图片」和大小，不铺原始文件名和缓存路径
                let brief = format!("手机图片 · {}", human_size(data.len() as u64));
                log(&format!("[relay] 收到图片，已缓存 {staged}"));
                push_hist(&sh, 4, 0, brief.clone(), brief, staged.clone());
                *sh.popup.lock().unwrap() = Some(Relay {
                    kind: 4,
                    title: "来自手机图片".into(),
                    // 图会直接画在通知上，不再报文件名
                    body: String::new(),
                    payload: staged,
                    icon: String::new(),
                });
            }
            Err(e) => log(&format!("[relay] 取图片失败: {e}")),
        }
    });
}

/// 图片先落这儿：程序自己目录下的缓存，不算「保存到电脑」
fn pic_cache_dir() -> std::path::PathBuf {
    data_dir().join("图片接力缓存")
}

// ---------------- 账号头像 ----------------

/// 头像缓存就放程序目录下，和 config.json 挨着。
/// 扩展名给真实的 `.jpg`——以前叫 `.img`，Windows 会把它当光盘映像，图标是个光驱样子。
/// 要不要重新下载看配置里的 `accountAvatar`：地址变了，调用方先 clear_avatar 再拉，
/// 这里只认「本地有没有图」，不再单独存一份 URL 记录。
pub fn avatar_path() -> std::path::PathBuf {
    data_dir().join("avatar.jpg")
}

/// 登录拿到头像地址后调这里：后台把图取回来落盘，界面下一轮重画就能贴上。
/// 取不到就什么也不做，账号卡继续显示那个「V」。
pub fn spawn_avatar(sh: Arc<Shared>, url: String) {
    let url = url.trim().to_string();
    if url.is_empty() {
        return;
    }
    // 老版本留下的一对 .img / .url 顺手清掉，不再维护
    let _ = std::fs::remove_file(data_dir().join("avatar.img"));
    let _ = std::fs::remove_file(data_dir().join("avatar.url"));
    let p = avatar_path();
    if p.exists() {
        return;
    }
    std::thread::spawn(move || {
        match http_get_bytes(&url) {
            Ok(b) if b.len() > 64 => {
                // 不是 JPEG 就不写，免得盘上躺一个扩展名骗人的文件
                if b.starts_with(&[0xFF, 0xD8]) {
                    match std::fs::write(&p, &b) {
                        Ok(_) => {
                            log(&format!("[avatar] 头像已缓存，{} 字节", b.len()));
                            sh.dirty.store(true, Ordering::Relaxed);
                        }
                        Err(e) => log(&format!("[avatar] 写缓存失败: {e}")),
                    }
                } else {
                    log(&format!("[avatar] 取回来的 {} 字节不是 JPEG，不存", b.len()));
                }
            }
            Ok(b) => log(&format!("[avatar] 取回来只有 {} 字节，不用", b.len())),
            Err(e) => log(&format!("[avatar] 下载失败: {e}")),
        }
    });
}

/// 退出登录、或换了个头像地址时把缓存清掉，下次换账号不会贴错图
pub fn clear_avatar() {
    let _ = std::fs::remove_file(avatar_path());
    let _ = std::fs::remove_file(data_dir().join("avatar.img"));
    let _ = std::fs::remove_file(data_dir().join("avatar.url"));
}

/// 取一个公开的 https 资源（头像这类），只发 GET、不带任何 cookie。
/// 走系统 WinHTTP，证书和代理都交给它，程序里不用另搭一套。
fn http_get_bytes(url: &str) -> Result<Vec<u8>, String> {
    use windows_sys::Win32::Networking::WinHttp::*;
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| "只支持 https 地址".to_string())?;
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    unsafe {
        let agent: Vec<u16> = "Vdrop/1.0\0".encode_utf16().collect();
        let sess = WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        );
        if sess.is_null() {
            return Err("WinHttpOpen 失败".into());
        }
        let _s = WinHttpHandle(sess);

        let hostw: Vec<u16> = host.encode_utf16().chain(std::iter::once(0)).collect();
        let conn = WinHttpConnect(sess, hostw.as_ptr(), 443, 0);
        if conn.is_null() {
            return Err("WinHttpConnect 失败".into());
        }
        let _c = WinHttpHandle(conn);

        let verb: Vec<u16> = "GET\0".encode_utf16().collect();
        let pathw: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let req = WinHttpOpenRequest(
            conn,
            verb.as_ptr(),
            pathw.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if req.is_null() {
            return Err("WinHttpOpenRequest 失败".into());
        }
        let _r = WinHttpHandle(req);

        if WinHttpSendRequest(req, std::ptr::null(), 0, std::ptr::null(), 0, 0, 0) == 0 {
            return Err(format!(
                "WinHttpSendRequest 失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        if WinHttpReceiveResponse(req, std::ptr::null_mut()) == 0 {
            return Err(format!(
                "WinHttpReceiveResponse 失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut status: u32 = 0;
        let mut sz: u32 = 4;
        let _ = WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            &mut status as *mut u32 as *mut core::ffi::c_void,
            &mut sz,
            std::ptr::null_mut(),
        );
        if status != 200 {
            return Err(format!("HTTP {status}"));
        }
        let mut out: Vec<u8> = Vec::new();
        loop {
            let mut avail: u32 = 0;
            if WinHttpQueryDataAvailable(req, &mut avail) == 0 || avail == 0 {
                break;
            }
            let mut buf = vec![0u8; avail as usize];
            let mut got: u32 = 0;
            if WinHttpReadData(
                req,
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                avail,
                &mut got,
            ) == 0
            {
                break;
            }
            buf.truncate(got as usize);
            out.extend_from_slice(&buf);
            // 头像用不着大图，超过 2MB 就不收了
            if out.len() > 2 * 1024 * 1024 {
                break;
            }
        }
        Ok(out)
    }
}

/// 用户点「复制」：把图片本身放进剪贴板（CF_DIB + CF_BITMAP），
/// 这样能直接粘到聊天窗口，不是粘一个文件
pub fn copy_image(path: &str) -> bool {
    use windows::core::HSTRING;
    use windows::Win32::Graphics::Gdi::{
        DeleteObject, GetDC, GetDIBits, ReleaseDC, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, HGDIOBJ,
        DIB_RGB_COLORS, HBITMAP,
    };
    use windows::Win32::Graphics::GdiPlus::{
        GdipCreateBitmapFromFile, GdipCreateHBITMAPFromBitmap, GdipDisposeImage, GdiplusShutdown,
        GdiplusStartup, GdiplusStartupInput, Status,
    };
    use windows_sys::Win32::Foundation::HGLOBAL;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows_sys::Win32::System::Ole::{CF_BITMAP, CF_DIB};

    struct GdiPlus(usize);
    impl Drop for GdiPlus {
        fn drop(&mut self) {
            unsafe { GdiplusShutdown(self.0) }
        }
    }

    unsafe {
        let mut token = 0usize;
        let input = GdiplusStartupInput {
            GdiplusVersion: 1,
            ..Default::default()
        };
        if GdiplusStartup(&mut token, &input, std::ptr::null_mut()) != Status(0) {
            log("[relay] GDI+ 起不来，图片复制失败");
            return false;
        }
        let _gp = GdiPlus(token);

        let wide = HSTRING::from(path);
        let mut bmp: *mut _ = std::ptr::null_mut();
        if GdipCreateBitmapFromFile(&wide, &mut bmp) != Status(0) || bmp.is_null() {
            log("[relay] 解不开这张图，复制失败");
            return false;
        }
        let mut hbm = HBITMAP::default();
        let st = GdipCreateHBITMAPFromBitmap(bmp, &mut hbm, 0x00FFFFFF);
        let _ = GdipDisposeImage(bmp as *mut _);
        if st != Status(0) || hbm.is_invalid() {
            log("[relay] 转位图失败");
            return false;
        }

        // 量一下尺寸，顺手做一份 CF_DIB：有些聊天窗口只认 DIB。
        // 注意 CF_DIB 是「头 + 像素」一整块，头必须自己拷到内存最前面
        let hdr = std::mem::size_of::<BITMAPINFOHEADER>();
        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader.biSize = hdr as u32;
        let hdc = GetDC(None);
        GetDIBits(hdc, hbm, 0, 0, None, &mut bmi, DIB_RGB_COLORS);
        let (w, h) = (bmi.bmiHeader.biWidth, bmi.bmiHeader.biHeight);
        let mut dib: Option<HGLOBAL> = None;
        if w > 0 && h > 0 {
            let size = (w as usize) * (h as usize) * 4;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB.0;
            bmi.bmiHeader.biSizeImage = size as u32;
            let mem = GlobalAlloc(GMEM_MOVEABLE, hdr + size);
            if !mem.is_null() {
                let p = GlobalLock(mem) as *mut u8;
                if !p.is_null() {
                    let bits = p.add(hdr) as *mut core::ffi::c_void;
                    let n = GetDIBits(hdc, hbm, 0, h as u32, Some(bits), &mut bmi, DIB_RGB_COLORS);
                    if n > 0 {
                        std::ptr::copy_nonoverlapping(
                            &bmi.bmiHeader as *const _ as *const u8,
                            p,
                            hdr,
                        );
                        dib = Some(mem);
                    }
                    GlobalUnlock(mem);
                }
            }
        }
        ReleaseDC(None, hdc);

        if OpenClipboard(std::ptr::null_mut()) == 0 {
            log("[relay] 剪贴板被别的程序占着");
            let _ = DeleteObject(HGDIOBJ(hbm.0));
            return false;
        }
        EmptyClipboard();
        // SetClipboardData 成功后句柄归剪贴板管，这里不能再释放
        let ok_dib = match dib {
            Some(m) => !SetClipboardData(CF_DIB as u32, m as *mut core::ffi::c_void).is_null(),
            None => false,
        };
        let ok_bmp = !SetClipboardData(
            CF_BITMAP as u32,
            hbm.0 as *mut core::ffi::c_void,
        )
        .is_null();
        CloseClipboard();
        log(&format!("[relay] 剪贴板写入 dib={ok_dib} bmp={ok_bmp}"));
        if !ok_dib && !ok_bmp {
            let _ = DeleteObject(HGDIOBJ(hbm.0));
            return false;
        }
    }
    log("[relay] 图片已放进剪贴板");
    true
}

fn fetch_pic(sh: &Arc<Shared>, path: &str) -> Result<Vec<u8>, String> {
    let (ip, token) = sh.snapshot();
    if ip.is_empty() || token.is_empty() {
        return Err("还没连接手机".into());
    }
    let r = phone_request(
        &ip,
        &token,
        "GET",
        &format!("/download/down_files?path={}", path.replace(' ', "%20")),
        None,
        None,
        false,
    )?;
    if r.status != 200 || r.body.is_empty() {
        return Err(format!("HTTP {}，{} 字节", r.status, r.body.len()));
    }
    Ok(r.body)
}

/// 两段剪贴板内容算不算同一段。
///
/// Windows 剪贴板会把 `\n` 变成 `\r\n`，有的程序还会在结尾补一个换行，
/// 直接比字符串就会把同一段内容看成「又复制了一次」。归一化之后再比。
pub fn clip_same(a: &str, b: &str) -> bool {
    fn norm(s: &str) -> String {
        s.replace("\r\n", "\n").replace('\r', "\n").trim().to_string()
    }
    norm(a) == norm(b)
}

/// 界面点「复制」时用：把文字放进剪贴板。
///
/// 这是本机自己发起的一次复制（比如把验证码放进剪贴板去粘到别处），
/// 不该再当成「电脑复制了新内容」推回手机，所以顺手把它记进 `clip_echo`——
/// 剪贴板监视线程读到一样的内容就不会发出去。
pub fn copy_text(sh: &Shared, t: &str) -> bool {
    let ok = set_clipboard(t);
    if ok {
        if let Ok(mut echo) = sh.clip_echo.lock() {
            *echo = t.to_string();
        }
    }
    ok
}

/// 界面点「打开」时用：图片这类本地文件，不限于 http
pub fn open_file(path: &str) -> bool {
    let op: Vec<u16> = "open\0".encode_utf16().collect();
    let file: Vec<u16> = format!("{path}\0").encode_utf16().collect();
    unsafe {
        let r = windows_sys::Win32::UI::Shell::ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
        );
        (r as isize) > 32
    }
}

fn hist_path() -> std::path::PathBuf {
    data_dir().join("relay_history.json")
}

fn save_hist(h: &[Hist]) {
    let arr: Vec<serde_json::Value> = h
        .iter()
        .map(|x| {
            serde_json::json!({
                "t": x.t, "kind": x.kind, "dir": x.dir, "text": x.text,
                "full": x.full, "url": x.url
            })
        })
        .collect();
    let body = serde_json::Value::Array(arr).to_string();
    let p = hist_path();
    // 先写临时文件再替换，写到一半断电也不会把历史写坏
    let tmp = p.with_extension("json.tmp");
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, &p);
    }
}

fn load_hist() -> Vec<Hist> {
    let s = match std::fs::read_to_string(hist_path()) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let v = match serde_json::from_str::<serde_json::Value>(&s) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    let mut dropped = 0usize;
    if let Some(arr) = v.as_array() {
        for e in arr {
            let text = e.get("text").and_then(|x| x.as_str()).unwrap_or("").to_string();
            // 老记录没有 full 字段，退回摘要，至少复制按钮还能用
            let full = match e.get("full").and_then(|x| x.as_str()) {
                Some(f) if !f.is_empty() => f.to_string(),
                _ => text.clone(),
            };
            let t = e.get("t").and_then(|x| x.as_str()).unwrap_or("").to_string();
            // 12.96 起时间带年月日时分秒。更早的只有 HH:MM，分不清是哪天，直接丢掉
            if !stamp_ok(&t) {
                dropped += 1;
                continue;
            }
            out.push(Hist {
                t,
                kind: e.get("kind").and_then(|x| x.as_u64()).unwrap_or(0) as u8,
                dir: e.get("dir").and_then(|x| x.as_u64()).unwrap_or(0) as u8,
                text,
                full,
                url: e.get("url").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            });
        }
    }
    if dropped > 0 {
        log(&format!("[hist] 清掉 {dropped} 条没有日期的旧记录"));
        save_hist(&out);
    }
    out
}

/// 时间戳是不是 YYYY-MM-DD HH:MM:SS（就数长度和分隔符，够用）
fn stamp_ok(t: &str) -> bool {
    let b: Vec<char> = t.chars().collect();
    if b.len() != 19 {
        return false;
    }
    b[4] == '-'
        && b[7] == '-'
        && b[10] == ' '
        && b[13] == ':'
        && b[16] == ':'
        && b.iter()
            .enumerate()
            .all(|(i, c)| matches!(i, 4 | 7 | 10 | 13 | 16) || c.is_ascii_digit())
}

/// 告诉手机这台电脑开了哪些接力能力。手机只推已经打开的那几项。
/// 字段名照官方的报文写（brower 少个 s 也是官方原样）。
fn pc_config(sh: &Shared) -> String {
    let clip = sh.on_clip.load(Ordering::Relaxed);
    let brower = sh.on_brower.load(Ordering::Relaxed);
    let code = sh.on_code.load(Ordering::Relaxed);
    let notify = sh.on_notify.load(Ordering::Relaxed);
    let pic = sh.on_pic.load(Ordering::Relaxed);
    let body = serde_json::json!({
        "update_place": "all",
        // 电话接力和原子笔记接力不做：一个常年静音用不上，一个要整套笔记同步
        "call": false,
        "phoneCall": false,
        "note_relay": false,
        "notify": notify,
        "notifyOn": notify,
        "brower": brower,
        "picture": pic,
        "verifyCode": code,
        "clipboard_switch": clip,
    });
    format!("PC_CONFIG:{body}")
}

impl Shared {
    /// 界面拨开关：记住状态，再把新的 PC_CONFIG 发给手机，手机按这个决定推不推
    pub fn set_relay(&self, clip: bool, brower: bool, code: bool, notify: bool, pic: bool) {
        self.on_clip.store(clip, Ordering::Relaxed);
        self.on_brower.store(brower, Ordering::Relaxed);
        self.on_code.store(code, Ordering::Relaxed);
        self.on_notify.store(notify, Ordering::Relaxed);
        self.on_pic.store(pic, Ordering::Relaxed);
        log(&format!(
            "[relay] 开关：剪贴板={clip} 链接={brower} 验证码={code} 通知={notify} 图片={pic}"
        ));
        self.outbox.lock().unwrap().push(pc_config(self));
    }
}

/// 读 Windows 剪贴板里的文字（CF_UNICODETEXT），没有文字就返回 None
fn get_clipboard() -> Option<String> {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT as u32) == 0 {
            return None;
        }
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let h = GetClipboardData(CF_UNICODETEXT as u32);
        if h.is_null() {
            CloseClipboard();
            return None;
        }
        let p = GlobalLock(h) as *const u16;
        if p.is_null() {
            CloseClipboard();
            return None;
        }
        let mut len = 0usize;
        while *p.add(len) != 0 && len < 200_000 {
            len += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, len));
        GlobalUnlock(h);
        CloseClipboard();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }
}

/// 电脑这边复制了东西：按官方格式推给手机。
/// 正文超过 60000 字节就分片，每片带同一个 msgId 和 total
fn send_clipboard(sh: &Arc<Shared>, text: &str) {
    let id = id_hex(16);
    let limit = 60_000usize;
    let mut shards: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut bytes = 0usize;
    for ch in text.chars() {
        let n = ch.len_utf8();
        if bytes + n > limit && !cur.is_empty() {
            shards.push(std::mem::take(&mut cur));
            bytes = 0;
        }
        cur.push(ch);
        bytes += n;
    }
    if !cur.is_empty() {
        shards.push(cur);
    }
    let total = shards.len();
    if total <= 1 {
        // 只有一片就不要套分片信封：手机端收到 {"msgId":...} 这种结构不会拆，
        // 会把整段 JSON 原样写进剪贴板。短文本直接推纯文本。
        sh.outbox
            .lock()
            .unwrap()
            .push(format!("CLIPBOARD_TEXT:{text}"));
    } else {
        for (i, part) in shards.iter().enumerate() {
            let body = serde_json::json!({
                "msgId": id,
                "currentShard": i + 1,
                "total": total,
                "shardValue": part,
            });
            sh.outbox
                .lock()
                .unwrap()
                .push(format!("CLIPBOARD_TEXT:{body}"));
        }
    }
    log(&format!(
        "[relay] 电脑剪贴板推给手机，{} 字，{} 片",
        text.chars().count(),
        total
    ));
    sh.relay_clip.store(true, Ordering::Relaxed);
    say(sh, "电脑复制的内容已同步到手机", 1);
}

/// 盯着电脑剪贴板：有变化就推给手机。
/// 手机推过来的内容会先写进 clip_echo，所以不会被当成电脑这边的新内容推回去
pub fn spawn_clip_watch(sh: Arc<Shared>) {
    std::thread::spawn(move || {
        let mut was_live = false;
        loop {
            if sh.stop.load(Ordering::Relaxed) {
                return;
            }
            let live = sh.st.lock().map(|g| g.phase == 2).unwrap_or(false)
                && sh.on_clip.load(Ordering::Relaxed);
            if !live {
                was_live = false;
                std::thread::sleep(Duration::from_millis(700));
                continue;
            }
            // 刚连上：先把电脑当前剪贴板记成基线，不然一连接就把上次的旧内容推过去
            if !was_live {
                was_live = true;
                if let Ok(mut echo) = sh.clip_echo.lock() {
                    *echo = get_clipboard().unwrap_or_default();
                }
                std::thread::sleep(Duration::from_millis(700));
                continue;
            }
            if let Some(t) = get_clipboard() {
                // 剪贴板里只有图片时取不到文字，别拿空串往手机上推
                if t.trim().is_empty() {
                    std::thread::sleep(Duration::from_millis(700));
                    continue;
                }
                let changed = {
                    let mut echo = sh.clip_echo.lock().unwrap();
                    if clip_same(&echo, &t) {
                        false
                    } else {
                        *echo = t.clone();
                        true
                    }
                };
                if changed {
                    send_clipboard(&sh, &t);
                    let brief: String = t.chars().take(80).collect();
                    *sh.last_clip.lock().unwrap() = brief.clone();
                    push_hist(&sh, 0, 1, brief, t.clone(), String::new());
                }
            }
            std::thread::sleep(Duration::from_millis(700));
        }
    });
}

/// 形如 `协议://...` 就算链接：http、https、ftp、file 这类都认，
/// 只是要求 scheme 以字母开头（淘宝口令那种 `3$xx$://` 不算）
pub fn looks_like_link(s: &str) -> bool {
    let s = s.trim();
    !s.is_empty() && !s.chars().any(|c| c.is_whitespace()) && has_uri_scheme(s)
}

fn has_uri_scheme(s: &str) -> bool {
    let Some((scheme, rest)) = s.trim().split_once("://") else {
        return false;
    };
    if rest.is_empty() || scheme.len() < 2 || scheme.len() > 32 {
        return false;
    }
    let mut cs = scheme.chars();
    let head = cs.next().unwrap_or(' ');
    head.is_ascii_alphabetic() && cs.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// 整段去掉左右空白后就是一个链接才返回它。
/// 不在一句话里挑链接：`git remote add origin http://...` 这种整串不是链接，不给「打开」
pub fn pick_link(s: &str) -> Option<String> {
    if looks_like_link(s) {
        Some(s.trim().to_string())
    } else {
        None
    }
}

/// 打开链接：按 `协议://` 一律交给系统，官方也支持各种协议的跳转
fn open_url(url: &str) -> bool {
    if !has_uri_scheme(url) {
        log(&format!("[relay] 这串不是链接，没打开: {url}"));
        return false;
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        log(&format!("[relay] 非网页协议，直接交给系统打开: {url}"));
    }
    let op: Vec<u16> = "open\0".encode_utf16().collect();
    let file: Vec<u16> = format!("{url}\0").encode_utf16().collect();
    unsafe {
        let r = windows_sys::Win32::UI::Shell::ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
        );
        (r as isize) > 32
    }
}

/// 给界面用的：点「打开」时开链接
pub fn open_link(url: &str) -> bool {
    open_url(url)
}

/// 取本机连到手机时会用的那块网卡地址
fn local_ip(remote: &str) -> String {
    if let Ok(s) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if s.connect((remote, 10380)).is_ok() {
            if let Ok(a) = s.local_addr() {
                return a.ip().to_string();
            }
        }
    }
    String::new()
}

/// 手机界面上显示的电脑名来自这条 SHADOW_LIKE:startup 里的 pcDeviceName。
/// 官方 pcDeviceId 只取设备号前 6 位，connectType 在扫码模式下是 SCAN。
fn shadow_like(sh: &Arc<Shared>, remote: &str) -> String {
    let (device, name, open_id, account) = {
        let c = sh.cfg.lock().unwrap();
        (c.device.clone(), c.name.clone(), c.account_open_id.clone(), c.account_name.clone())
    };
    let short: String = device.chars().take(6).collect();
    *PC_DEVID.lock().unwrap() = Some(short.clone());
    // 免扫码直连拿到的会话，手机侧记的是 WLAN；扫码进来的记 SCAN
    let ctype = if sh.pair_mode.load(Ordering::Relaxed) { "WLAN" } else { "SCAN" };
    // 剪贴板只做文本，所以这里只报 anywhere_control / super_clipboard，
    // 不再报 vdfs（图片拉取那条链已经去掉了）
    let (pc_key, pc_iv) = {
        let mut g = PC_KEY_PAIR.lock().unwrap();
        g.get_or_insert_with(|| (id_hex(32), id_hex(16))).clone()
    };
    let rp = RELAY_BIND.load(Ordering::Relaxed);
    let mut apps = Vec::new();
    if rp > 0 {
        apps.push(serde_json::json!({
            "appName": "anywhere_control",
            "isSupported": true,
            "port": rp,
            "version": 100
        }));
        apps.push(serde_json::json!({
            "appName": "super_clipboard",
            "isSupported": true,
            "switchEnable": true,
            "port": rp,
            "version": 100
        }));
    }
    apps.push(serde_json::json!({"appName": "vivo_relay", "version": 1}));
    let body = serde_json::json!({
        "type": "startup",
        "data": {
            "version": 1,
            "pcInfo": {
                "ip": local_ip(remote),
                "pcDeviceId": short,
                "pcDeviceName": name,
                "key": pc_key,
                "iv": pc_iv,
                "accountOpenId": open_id,
                "accountName": account,
                "connectType": ctype,
            },
            "appInfo": apps,
        }
    });
    format!("SHADOW_LIKE:{body}")
}

/// 官方 startup 之后紧跟一条 ready，声明 relay / vdfs 两端通道就绪。
/// 手机侧收到这条才会把「接力」相关的入口放出来。
fn shadow_ready() -> String {
    "SHADOW_LIKE:".to_string()
        + &serde_json::json!({
            "type": "ready",
            "data": {"state": {"relay": true, "vdfsServer": true, "vdfsClient": true}}
        })
        .to_string()
}

/// 手机的“叫醒”端口：常开，只有 PC 主动连它、并当场拿到允许，手机才会把 10380 开起来。
const HANDSHAKE_PORT: u16 = 10191;

/// 诊断用：手机的 10191 现在通不通（只看 TCP 连得上，不做握手）
pub fn probe_phone(ip: &str) -> bool {
    use std::net::{TcpStream, ToSocketAddrs};
    use std::time::Duration;
    let Ok(mut addrs) = (ip, HANDSHAKE_PORT).to_socket_addrs() else {
        return false;
    };
    let Some(addr) = addrs.next() else { return false };
    TcpStream::connect_timeout(&addr, Duration::from_millis(900)).is_ok()
}
/// 帧头：10 字节魔数 + 4 字节大端长度 + JSON 正文
const HS_MAGIC: &[u8; 10] = b"PAY_LOAD_1";

/// 官方客户端把连过的设备记在 `%APPDATA%\pcsuite\historyPhone.json`。
/// 里面有两样正是握手缺的：`strongToken`（确认式那帧的 token）和
/// `pre.ext.seeds`（免授权那帧按 IP 给的 seed）。不依赖官方组件，直接读记录。
fn pcsuite_history() -> Option<serde_json::Value> {
    let appdata = std::env::var("APPDATA").ok()?;
    let path = std::path::Path::new(&appdata)
        .join("pcsuite")
        .join("historyPhone.json");
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn pcsuite_strong_token() -> Option<String> {
    let v = pcsuite_history()?;
    if let Some(s) = v
        .pointer("/last_time_phone/strongToken")
        .and_then(|x| x.as_str())
    {
        if !s.is_empty() {
            return Some(s.to_string());
        }
    }
    for (_, d) in v.get("HISTORY_DEVICE_MAP")?.as_object()? {
        if let Some(s) = d.get("strongToken").and_then(|x| x.as_str()) {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn pcsuite_account() -> Option<String> {
    let v = pcsuite_history()?;
    if let Some(s) = v
        .pointer("/last_time_phone/pre/account")
        .and_then(|x| x.as_str())
    {
        if !s.is_empty() {
            return Some(s.to_string());
        }
    }
    for (_, d) in v.get("HISTORY_DEVICE_MAP")?.as_object()? {
        if let Some(s) = d.pointer("/pre/account").and_then(|x| x.as_str()) {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

/// seeds 的键是 IP 把点换成下划线，例如 `192_168_1_8`
fn pcsuite_seed(ip: &str) -> Option<String> {
    let v = pcsuite_history()?;
    let key = ip.replace('.', "_");
    for (_, d) in v.get("HISTORY_DEVICE_MAP")?.as_object()? {
        let p = format!("/pre/ext/seeds/{key}");
        if let Some(s) = d.pointer(&p).and_then(|x| x.as_str()) {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

/// 免扫码的第一步：向 10191 要一次连接许可，返回本次会话用的新 token。
///
/// 手机认可就回 `bytes:[1]`，随后 10380 自己打开；已经有别的设备连着时回 `bytes:[11]`。
/// token 优先用官方客户端记录里的 strongToken（同账号已授权过的那把），
/// 记录里没有才现造 64 位十六进制。
fn handshake(sh: &Arc<Shared>, ip: &str) -> Result<String, String> {
    let want = sh.cfg.lock().unwrap().no_confirm;
    if !want {
        return handshake_ct(sh, ip, 1);
    }
    match handshake_ct(sh, ip, 2) {
        Ok(t) => Ok(t),
        Err(e) => {
            // 手机正被别的电脑占着时，回落去弹窗也没用，直接如实报错
            if e.contains("正连着别的电脑") {
                return Err(e);
            }
            // 免确认被手机挡下（回包里 connect_status:false，缺官方 sign）时
            // 不再让用户干等，立刻放一次弹窗确认
            log(&format!("[hs] 免确认没被放行（{e}），回落成手机上点允许"));
            // 只有真被挡下才说要人去点，不然同账号设备免确认也提示「点允许」是假的
            say(
                sh,
                &format!("{} 要你手机上点一次「允许」", sh.display_name()),
                3,
            );
            handshake_ct(sh, ip, 1)
        }
    }
}

fn handshake_ct(sh: &Arc<Shared>, ip: &str, ct: u8) -> Result<String, String> {
    let (name, mac, open_id) = {
        let c = sh.cfg.lock().unwrap();
        (c.name.clone(), c.mac.clone(), c.account_open_id.clone())
    };
    // 官方这一帧的 account 是脱敏手机号（如 138****5678），不是空串。
    // 手机判断「同账号可免确认」大概率就靠它，所以优先用官方记录里的值。
    let mut account = sh.phone_user.lock().map(|g| g.clone()).unwrap_or_default();
    if account.is_empty() {
        if let Some(a) = pcsuite_account() {
            log(&format!("[hs] 用客户端记录里的 account={a}"));
            account = a;
        }
    }
    // 抓包实证（_分析工具\official_connect.pcapng 58.01s）：官方这一帧的 open_Id
    // 是完整 openid `0123456789abcdef`，不是空串
    let oid_send = open_id.clone();
    let token = match pcsuite_strong_token() {
        Some(t) => {
            log(&format!("[hs] 用客户端记录里的 strongToken={t}"));
            t
        }
        None => id_hex(64),
    };
    // connectType 1 = 首次连接，手机上会弹一次确认。实测 connectType 2 被手机回
    // bytes:[2] + {"auth_status":true,"connect_status":false}：账号认了，但没有 sign 就不放行
    let extra = if ct == 2 {
        // 照抄官方 wlanBuildConnData 的那一帧：seed 是 uuid，sign 由 masterKey 算
        // 先测只带开关不带 sign 会不会被放行
        let seed = match pcsuite_seed(ip) {
            Some(s) => {
                log(&format!("[hs] 用客户端记录里的 seed={s}"));
                s
            }
            None => uuid(),
        };
        // 官方这一帧带 112 字节 sign（由 masterKey 派生，真值我们造不出）。
        // 先按官方形状塞同长度随机值：配合前面 bytes:[22] 探路，用来判定手机
        // 拒绝的理由到底是「没探路就发连接帧」还是「sign 内容不对」。
        let sign = id_hex(224);
        format!(
            "{{\"connectType\":2,\"isAutoConnect\":\"1\",\"isAutoConnectNew\":\"1\",\"pcPcsuiteVersion\":720,\"seed\":\"{seed}\",\"sign\":\"{sign}\"}}"
        )
    } else {
        format!("{{\"connectType\":{ct},\"token\":\"{token}\"}}")
    };
    let body = serde_json::json!({
        "account": account,
        "bytes": [0],
        "channel": 0,
        "deviceName": name,
        "extra_info": extra,
        "id": 87654321,
        "open_Id": oid_send,
        "service_id": "com.vivo.pcsuite.SERVICE",
        "target_id": mac.to_lowercase(),
        "type": 1,
    })
    .to_string();

    let addr = resolve(ip, HANDSHAKE_PORT).map_err(|e| format!("地址解析失败: {e}"))?;
    let mut tcp = TcpStream::connect_timeout(&addr, Duration::from_millis(1500))
        .map_err(|e| format!("连不上手机 {ip}:{HANDSHAKE_PORT}（{e}）"))?;
    let _ = tcp.set_nodelay(true);
    // 手机上要人来点「允许」时给足一分钟，超时就当对方拒绝
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(3)));

    // 抓包实证：官方在同一条连接上先发一帧 bytes:[22] 探路，手机回 bytes:[23]
    // （auth_status:true），之后才发 connectType 帧，手机回 bytes:[1] 放行。
    // 全程 1.9 秒、手机零确认。之前我们上来就发连接帧，手机回 [28]。
    let probe = serde_json::json!({
        "account": account.clone(),
        "bytes": [22],
        "channel": 0,
        "deviceName": name.clone(),
        "id": 87654321,
        "open_Id": oid_send.clone(),
        "service_id": "com.vivo.pcsuite.SERVICE",
        "target_id": mac.to_lowercase(),
        "type": 1,
    })
    .to_string();
    log(&format!("[hs] 探路[22] -> {probe}"));
    hs_send(&mut tcp, &probe)?;
    match hs_read(&mut tcp) {
        Ok((pv, pt)) => {
            let st = pv
                .get("bytes")
                .and_then(|b| b.as_array())
                .and_then(|a| a.first())
                .and_then(|x| x.as_i64());
            log(&format!(
                "[hs] 探路[22] <- status={st:?} {}",
                pt.chars().take(240).collect::<String>()
            ));
        }
        Err(e) => log(&format!("[hs] 探路[22] 没回应（{e}），照样发连接帧")),
    }

    log(&format!("[hs] -> {body}"));
    hs_send(&mut tcp, &body)?;
    let (v, text) = hs_read(&mut tcp)?;
    log(&format!("[hs] <- {}", text.chars().take(400).collect::<String>()));
    // 只有对方真的答应了（bytes:[1]）才认回包里的账号信息。
    // 扫网段时可能连到同一网段的别人手机，它回的 open_Id 是那个账号的，
    // 之前无条件记下来，会把配置里的账号改成别人的
    let status = v
        .get("bytes")
        .and_then(|b| b.as_array())
        .and_then(|a| a.first())
        .and_then(|x| x.as_i64());
    if status == Some(1) {
        // 回应里带着手机登录的账号（脱敏形式），气泡里直接用它
        if let Some(acc) = v.get("account").and_then(|a| a.as_str()) {
            if !acc.trim().is_empty() {
                *sh.phone_user.lock().unwrap() = acc.to_string();
            }
        }
        // 真正的账号 open_id 在这条回应的 open_Id 里
        if let Some(oid) = v.get("open_Id").and_then(|a| a.as_str()) {
            if !oid.trim().is_empty() {
                let changed = {
                    let mut c = sh.cfg.lock().unwrap();
                    let ch = c.account_open_id != oid;
                    if ch {
                        c.account_open_id = oid.to_string();
                    }
                    ch
                };
                if changed {
                    log(&format!("[hs] 记下账号 open_id={oid}"));
                    sh.cfg.lock().unwrap().save();
                }
            }
        }
    }
    match status {
        Some(1) => Ok(token),
        Some(2) => Err("拒绝|手机拒绝了这次连接".into()),
        Some(11) => Err("拒绝|手机正连着别的电脑，先在手机上断开".into()),
        Some(code) => Err(format!("拒绝|手机没有允许这次连接（状态码 {code}）")),
        None => Err("拒绝|手机没有允许这次连接".into()),
    }
}

/// 发一帧：10 字节 magic + 4 字节大端长度 + JSON 体（官方的 `PAY_LOAD_1` 帧格式）
fn hs_send(tcp: &mut TcpStream, body: &str) -> Result<(), String> {
    let mut frame = Vec::with_capacity(body.len() + 14);
    frame.extend_from_slice(HS_MAGIC);
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(body.as_bytes());
    tcp.write_all(&frame).map_err(|e| format!("发送失败: {e}"))?;
    let _ = tcp.flush();
    Ok(())
}

/// 读一帧，返回（JSON，原文）。探路帧和连接帧都在同一条连接上，各读一次
fn hs_read(tcp: &mut TcpStream) -> Result<(serde_json::Value, String), String> {
    let mut buf = vec![0u8; 14 + 64 * 1024];
    let mut got = 0usize;
    let total = loop {
        if got >= 14 {
            if &buf[..10] != HS_MAGIC {
                return Err("手机回了看不懂的报文".into());
            }
            let len = u32::from_be_bytes([buf[10], buf[11], buf[12], buf[13]]) as usize;
            if len == 0 || len > 64 * 1024 {
                return Err(format!("报文长度异常: {len}"));
            }
            if got >= 14 + len {
                break 14 + len;
            }
        }
        let n = tcp.read(&mut buf[got..]).map_err(|e| {
            if e.kind() == std::io::ErrorKind::WouldBlock
                || e.kind() == std::io::ErrorKind::TimedOut
            {
                "拒绝|连接超时，手机没有响应".to_string()
            } else {
                format!("等手机回应出错（{e}）")
            }
        })?;
        if n == 0 {
            return Err("拒绝|手机拒绝了这次连接".into());
        }
        got += n;
    };

    let v: serde_json::Value =
        serde_json::from_slice(&buf[14..total]).map_err(|e| format!("回应解析失败: {e}"))?;
    let text = String::from_utf8_lossy(&buf[14..total]).to_string();
    Ok((v, text))
}

// ---------------- 局域网发现 ----------------
/// 只发一帧 bytes:[22] 探路，从回包认出这是不是本账号那台手机。
/// 探路帧手机不弹确认（官方自己每帧都先发 22），所以扫到别人家的手机也不会打扰对方。
/// 判据：回包 open_Id 是我们自己的回声、不作数；认 `account`（手机侧脱敏号）
/// 尾号 + extra_info 里的 auth_status:true。
/// 对一台设备发一帧静默探路，读回它的身份：`(是不是本账号, 手机脱敏号)`。
/// 帧不带任何可见提示，对方手机不会弹确认（实测 .17/.21 两台都没弹）。
fn probe_ident(sh: &Arc<Shared>, ip: &str) -> Option<(bool, String, String)> {
    let (name, mac, oid) = {
        let c = sh.cfg.lock().unwrap();
        (c.name.clone(), c.mac.clone(), c.account_open_id.clone())
    };
    if oid.trim().is_empty() {
        return None;
    }
    let mut account = sh.phone_user.lock().map(|g| g.clone()).unwrap_or_default();
    if account.is_empty() {
        account = pcsuite_account().unwrap_or_default();
    }
    let probe = serde_json::json!({
        "account": account.clone(),
        "bytes": [22],
        "channel": 0,
        "deviceName": name,
        "id": 87654321,
        "open_Id": oid,
        "service_id": "com.vivo.pcsuite.SERVICE",
        "target_id": mac.to_lowercase(),
        "type": 1,
    })
    .to_string();
    let sa: SocketAddr = format!("{ip}:{HANDSHAKE_PORT}").parse().ok()?;
    let mut tcp = TcpStream::connect_timeout(&sa, Duration::from_millis(400)).ok()?;
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_read_timeout(Some(Duration::from_millis(1200)));
    let _ = tcp.set_write_timeout(Some(Duration::from_millis(1000)));
    hs_send(&mut tcp, &probe).ok()?;
    let (v, text) = hs_read(&mut tcp).ok()?;
    let racc = v.get("account").and_then(|x| x.as_str()).unwrap_or_default();
    let tid = v.get("target_id").and_then(|x| x.as_str()).unwrap_or_default();
    // extra_info 是转义过的 JSON 字符串：{"forwardData":"{\"auth_status\":true,...}"}
    // 直接找 "auth_status":true 会被反斜杠挡住，先去掉反斜杠再判断
    let extra = v
        .get("extra_info")
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .replace('\\', "");
    let auth = extra.contains("\"auth_status\":true");
    let rid = v.get("open_Id").and_then(|x| x.as_str()).unwrap_or_default();
    let oid = sh.cfg.lock().unwrap().account_open_id.clone();
    // 手机侧的脱敏号和本机记录只共享尾部数字：138****5678 / 138****5678 都是 98
    let tail = |s: &str| -> String { s.chars().rev().take_while(|c| c.is_ascii_digit()).take(2).collect::<String>().chars().rev().collect() };
    let mine = !account.is_empty() && tail(&account) == tail(racc) && !tail(&account).is_empty();
    // 另一台 vivo（139****3275）回的是它自己的 open_Id，不是我们的回声，
    // 所以 open_Id 相同也能作为同账号的旁证
    let same_oid = !oid.trim().is_empty() && rid.eq_ignore_ascii_case(oid.trim());
    log(&format!(
        "[scan] {ip} 回包 account={racc} target={tid} auth={auth} 尾号={mine} oid={same_oid} | {}",
        text.chars().take(400).collect::<String>()
    ));
    // 别人的手机也带脱敏号回来，留着给界面显示「这是谁的手机」；
    // 能不能连另说：只有 auth 且身份对得上才算本账号。
    // 第三个值是设备侧报的 target_id，设备级「不自动连接」就按它记
    Some((auth && (mine || same_oid), racc.to_string(), tid.to_string()))
}

/// 只看「是不是本账号那台」，认到就回它的地址
fn probe_own(sh: &Arc<Shared>, ip: &str) -> Option<String> {
    match probe_ident(sh, ip) {
        Some((true, _, _)) => Some(ip.to_string()),
        _ => None,
    }
}

/// 扫一遍 /24，把本账号那台手机认出来：先试上次的地址，再并行探活 10191，逐个验身份
fn claim_own(sh: &Arc<Shared>) -> Option<String> {
    let last = sh.cfg.lock().unwrap().last_ip.clone();
    if !last.trim().is_empty() {
        if let Some(ip) = probe_own(sh, &last) {
            return Some(ip);
        }
    }
    let base = local_base()?;
    let me = local_ip(&format!("{base}.1"));
    let mut hs = Vec::new();
    for n in 1..=254u16 {
        let ip = format!("{base}.{n}");
        if ip == me {
            continue;
        }
        hs.push(std::thread::spawn(move || {
            let sa: SocketAddr = format!("{ip}:{HANDSHAKE_PORT}").parse().ok()?;
            TcpStream::connect_timeout(&sa, Duration::from_millis(300))
                .ok()
                .map(|_| ip)
        }));
    }
    let mut live = Vec::new();
    for h in hs {
        if let Ok(Some(ip)) = h.join() {
            live.push(ip);
        }
    }
    log(&format!("[scan] {} 里 {} 台主机 10191 应答", base, live.len()));
    for ip in live {
        if sh.stop.load(Ordering::Relaxed) || !auto_wanted(sh) {
            return None;
        }
        if let Some(ip) = probe_own(sh, &ip) {
            return Some(ip);
        }
    }
    None
}

/// 自动连接开着的时候，断线后就靠这个把设备重新认回来：认到就回主循环握手，
/// 认不到就退避再扫（3s、6s、10s 封顶）。用户点断开或关掉开关立刻退。
fn auto_claim(sh: &Arc<Shared>) {
    if !auto_wanted(sh) {
        return;
    }
    let mut round = 0u32;
    loop {
        if sh.stop.load(Ordering::Relaxed) || !auto_wanted(sh) {
            log("[auto] 自动连接已关，停止重连");
            return;
        }
        if sh.want_drop.swap(false, Ordering::Relaxed) {
            log("[auto] 用户点了断开，停止重连");
            return;
        }
        round += 1;
        if round == 1 || round % 5 == 0 {
            log(&format!("[auto] 第 {round} 轮重新认领设备"));
        }
        sh.set_state(1, if round == 1 { "正在重新寻找设备…" } else { "正在自动重连…" });
        if let Some(ip) = claim_own(sh) {
            let old = {
                let mut c = sh.cfg.lock().unwrap();
                let old = c.last_ip.clone();
                if old != ip {
                    c.last_ip = ip.clone();
                    c.save();
                }
                old
            };
            if old != ip {
                log(&format!("[auto] 手机换了地址 {old} -> {ip}"));
            }
            log(&format!("[auto] 认到本账号设备 {ip}，开始握手"));
            *sh.ip.lock().unwrap() = ip;
            *sh.token.lock().unwrap() = String::new();
            return;
        }
        let wait = if round == 1 { 3 } else if round == 2 { 6 } else { 10 };
        std::thread::sleep(Duration::from_secs(wait));
    }
}

/// 本机所在的 /24 网段，例如 192.168.1
fn local_base() -> Option<String> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    // 不真发包，只为让系统选出出口网卡，拿到本机的内网地址
    s.connect("223.5.5.5:53").ok()?;
    let ip = s.local_addr().ok()?.ip().to_string();
    let seg: Vec<&str> = ip.split('.').collect();
    if seg.len() == 4 {
        Some(format!("{}.{}.{}", seg[0], seg[1], seg[2]))
    } else {
        None
    }
}

/// 扫一遍局域网：谁在 10191 上应答，且回包证明是本账号的设备，才算一台可连的设备。
/// 已登录账号时会多发一帧静默探路验身份（别人家的手机不会因此弹确认）；
/// 没登录时退回只看端口连通。不调官方接口、不改配置。
///
/// 扫描时跟状态栏说一句话，直接写进那一个槽
fn push_scan_msg(sh: &Arc<Shared>, text: &str, kind: u8) {
    say(sh, text, kind);
}

/// 扫描收尾：放开忙碌标志，把结果交给状态栏
/// （时间戳由状态栏自己加，这里只说「扫到几台」，别写两遍时间）
fn finish_scan(sh: &Arc<Shared>, n: usize, hint: &str) {
    // 0 台时 hint 就是整句话：调用方要自己说清是「真没有」还是「这一轮没扫到、列表还留着上次的」，
    // 免得状态栏写「一台都没扫到」而下面还列着设备
    let text = if n > 0 {
        format!("扫到 {n} 台设备")
    } else if hint.is_empty() {
        "一台都没扫到".to_string()
    } else {
        hint.to_string()
    };
    push_scan_msg(sh, &text, 0);
    sh.scan_busy.store(false, Ordering::Relaxed);
    sh.dirty.store(true, Ordering::Relaxed);
}

/// 本机现在有没有网：能否为出网选出一块网卡、拿到内网地址。
/// 只做本地判断（UDP connect 不真发包），不碰官方接口
pub fn net_up() -> bool {
    local_base().is_some()
}

pub fn scan_lan(sh: Arc<Shared>) {
    // 上一轮还没跑完就不重开，界面那边按钮也是置灰的
    if sh.scan_busy.swap(true, Ordering::Relaxed) {
        return;
    }
    push_scan_msg(&sh, "正在搜索局域网里的设备…", 3);
    std::thread::spawn(move || {
        let base = match local_base() {
            Some(b) => b,
            None => {
                finish_scan(&sh, 0, "网络未连接 · 先连上 Wi-Fi 或热点");
                return;
            }
        };
        // 本机自己也可能在 10191 上应答（自连），列表里不能出现自己
        let me = local_ip(&format!("{base}.1"));
        let can_verify = !sh.cfg.lock().unwrap().account_open_id.trim().is_empty();
        let mut found: Vec<Dev> = Vec::new();
        let mut hs = Vec::new();
        for last in 1..=254u16 {
            let probe = format!("{base}.{last}");
            let ret = probe.clone();
            hs.push(std::thread::spawn(move || {
                let sa: std::net::SocketAddr =
                    format!("{probe}:{HANDSHAKE_PORT}").parse().ok()?;
                std::net::TcpStream::connect_timeout(&sa, Duration::from_millis(350))
                    .ok()
                    .map(|_| ret)
            }));
        }
        for h in hs {
            if let Ok(Some(ip)) = h.join() {
                if ip == me {
                    continue;
                }
                // 已登录账号：只收凭证能对上的设备。实测 192.168.1.60 是别人的手机
                // （account=139****3275、回 bytes:[2]），摆进列表只会导致误点
                let mut acct = String::new();
                let mut tid = String::new();
                if can_verify {
                    match probe_ident(&sh, &ip) {
                        Some((true, a, t)) => {
                            acct = a;
                            tid = t;
                        }
                        _ => continue,
                    }
                }
                found.push(Dev {
                    ip,
                    name: String::new(),
                    acct,
                    tid,
                });
            }
        }
        let (last_ip, last_name) = {
            let c = sh.cfg.lock().unwrap();
            (c.last_ip.clone(), c.last_name.clone())
        };
        for d in found.iter_mut() {
            d.name = if d.ip == last_ip && !last_name.is_empty() {
                last_name.clone()
            } else {
                // 同账号但没连过：昵称也拿不到，不编
                "未知名设备".to_string()
            };
        }
        found.sort_by_key(|d| d.ip != last_ip);
        found.dedup_by(|a, b| a.ip == b.ip);
        log(&format!(
            "[lan] 扫到 {} 台: {:?}",
            found.len(),
            found.iter().map(|d| d.ip.clone()).collect::<Vec<_>>()
        ));
        if found.is_empty() {
            // 一台都没扫到（手机锁屏、App 在后台、换了网都会这样）。
            // 列表里有上次的结果就不清空，但话要说清是「这一轮没扫到」，
            // 不能一边说「一台都没扫到」一边下面还列着手机
            let kept = sh.devs.lock().map(|d| d.len()).unwrap_or(0);
            log(&format!("[lan] 这一轮没扫到设备，保留原有列表（{kept} 条）"));
            finish_scan(
                &sh,
                0,
                if kept > 0 {
                    "这一轮没扫到 · 下面还是上次的结果"
                } else {
                    "一台都没扫到 · 手机锁屏或办公套件在后台时扫不到"
                },
            );
            return;
        }
        let n = found.len();
        // 扫之前先记下该不该顺手连上：自动连接的前提齐了、而且现在确实没连着
        let want_auto = auto_wanted(&sh)
            && sh.st.lock().map(|g| g.phase == 0).unwrap_or(false)
            && sh.ip.lock().map(|s| s.is_empty()).unwrap_or(true);
        // 设备级「自动连接」关掉的那台不连。账号下别的设备（比如平板）没关就照连，
        // 全局开关与设备级开关是「与」的关系
        let first = {
            let off = sh.cfg.lock().map(|c| c.auto_off.clone()).unwrap_or_default();
            found
                .iter()
                .find(|d| d.tid.is_empty() || !off.contains(&d.tid))
                .map(|d| d.ip.clone())
        };
        *sh.devs.lock().unwrap() = found;
        finish_scan(&sh, n, "");
        // 认到就自动连第一台（排序已把「上次连过的地址」排在最前）。
        // 用户手动点过断开、或这台被单独关掉自动连接时都不连
        if want_auto {
            if let Some(ip) = first {
                log(&format!("[auto] 局域网里认到 {ip}，直接连上"));
                connect_ip(&sh, &ip);
            }
        }
    });
}

/// 退出登录时调：把「同账号设备」列表清掉。这些设备是靠令牌认出来的，
/// 令牌没了就不该再摆在列表里让人点
pub fn clear_account_devices(sh: Arc<Shared>) {
    let mut d = sh.devs.lock().unwrap();
    if !d.is_empty() {
        log(&format!("[account] 退出登录，清掉 {} 台同账号设备", d.len()));
        d.clear();
    }
    drop(d);
    sh.dirty.store(true, Ordering::Relaxed);
}

/// 局域网搜索页用：/24 全量扫，10191 应答就列出来，**不按账号过滤**。
/// 已登录时多发一帧静默探路，把本账号那台标出来；别人的手机因此不会弹确认。
pub fn scan_all(sh: Arc<Shared>) {
    if sh.scan_busy.swap(true, Ordering::Relaxed) {
        return;
    }
    push_scan_msg(&sh, "正在搜索局域网里的设备…", 3);
    std::thread::spawn(move || {
        let base = match local_base() {
            Some(b) => b,
            None => {
                finish_scan(&sh, 0, "网络未连接 · 先连上 Wi-Fi 或热点");
                return;
            }
        };
        let me = local_ip(&format!("{base}.1"));
        let (can_verify, last_name) = {
            let c = sh.cfg.lock().unwrap();
            (!c.account_open_id.trim().is_empty(), c.last_name.clone())
        };
        let mut hs = Vec::new();
        for n in 1..=254u16 {
            let ip = format!("{base}.{n}");
            hs.push(std::thread::spawn(move || {
                let sa: SocketAddr = format!("{ip}:{HANDSHAKE_PORT}").parse().ok()?;
                TcpStream::connect_timeout(&sa, Duration::from_millis(300))
                    .ok()
                    .map(|_| ip)
            }));
        }
        let mut out: Vec<LanDev> = Vec::new();
        for h in hs {
            if let Ok(Some(ip)) = h.join() {
                if ip == me {
                    continue;
                }
                // 一次探路同时拿「是不是本账号」和「脱敏号」，别对同一台发两遍
                let (own, acct) = if can_verify {
                    match probe_ident(&sh, &ip) {
                        Some((o, a, _)) => (o, a),
                        None => (false, String::new()),
                    }
                } else {
                    (false, String::new())
                };
                out.push(LanDev {
                    // 昵称只有本账号那台拿得到（手机自己报的 deviceName）。
                    // 别人的手机在 10191 回包里不带昵称字段，只有 account/open_Id/target_id，
                    // 硬编一个「vivo 设备」就是编，这里如实写「未知名设备」
                    name: if own && !last_name.is_empty() {
                        last_name.clone()
                    } else {
                        "未知名设备".to_string()
                    },
                    ip,
                    acct,
                    own,
                });
            }
        }
        out.sort_by_key(|d| (!d.own, d.ip.clone()));
        log(&format!(
            "[lan] 局域网搜索 {} 台: {:?}",
            out.len(),
            out.iter()
                .map(|d| format!("{}({},{})", d.ip, if d.own { "本账号" } else { "其他" }, if d.acct.is_empty() { "无号" } else { d.acct.as_str() }))
                .collect::<Vec<_>>()
        ));
        let n = out.len();
        // 全量搜索是用户主动点的「搜索局域网设备」，就按本轮真实结果摆：一台没扫到就清空，
        // 不留上一次的旧条目（同账号列表那边才保留上次结果，两边语义不同）
        *sh.all_devs.lock().unwrap() = out;
        finish_scan(
            &sh,
            n,
            if n == 0 {
                "一台都没扫到 · 先看手机上的办公套件开着没"
            } else {
                ""
            },
        );
    });
}

/// 这台设备允不允许自动连接：先看设备级名单（按 `target_id` 记），
/// 拿不到 tid（还没认出真实身份）就按允许算，最终还要过全局开关那一关
pub fn dev_auto_on(sh: &Arc<Shared>, tid: &str) -> bool {
    if tid.trim().is_empty() {
        return true;
    }
    let c = sh.cfg.lock().unwrap();
    !c.auto_off.iter().any(|x| x.eq_ignore_ascii_case(tid))
}

/// 界面上拨一台设备的「自动连接」开关：返回拨完之后是不是开着
pub fn toggle_dev_auto(sh: &Arc<Shared>, tid: &str) -> bool {
    if tid.trim().is_empty() {
        return true;
    }
    let mut c = sh.cfg.lock().unwrap();
    let tid = tid.to_string();
    if let Some(pos) = c.auto_off.iter().position(|x| x.eq_ignore_ascii_case(&tid)) {
        c.auto_off.remove(pos);
        c.save();
        log(&format!("[auto] 设备 {tid}：打开自动连接"));
        true
    } else {
        c.auto_off.push(tid.clone());
        c.save();
        log(&format!("[auto] 设备 {tid}：关掉自动连接"));
        false
    }
}

/// 界面定时器每 2 秒调一次：只要「登录过账号 + 自动连接开着 + 用户没手动断开 + 现在有网」，
/// 而此刻确实没连着，就去把手机找回来。找回分两级：
/// 一级——探上次那个地址（一帧静默探路，很轻），手机还在原地就在两秒内接上；
/// 二级——地址不通（DHCP 换了 IP、换了网段）才全段扫一遍，扫到由 `scan_lan` 自己连上。
/// 单点探路不限频率，全段扫至少隔 10 秒：探路只是一个 TCP 连接加一帧 JSON，
/// 扫 /24 是 254 个并发连接，不能每两秒来一遍
pub fn auto_tick(sh: Arc<Shared>) {
    if !auto_wanted(&sh) {
        return;
    }
    // 已连接 / 正在连接：不插手，也不扫描
    if sh.st.lock().map(|g| g.phase != 0).unwrap_or(true) {
        return;
    }
    // 主循环手上已经有地址、正要去握手：等它的结果
    if !sh.ip.lock().map(|s| s.is_empty()).unwrap_or(false) {
        return;
    }
    // 已经有扫描在跑：等它，它扫到本账号设备会自己发起连接
    if sh.scan_busy.load(Ordering::Relaxed) {
        return;
    }
    // 上一轮认领还没跑完：不叠加
    if sh.auto_busy.swap(true, Ordering::Relaxed) {
        return;
    }
    std::thread::spawn(move || {
        let last = sh.cfg.lock().map(|c| c.last_ip.clone()).unwrap_or_default();
        // 全段扫的间隔：一般 10 秒。上次那台被单独关掉自动连接时拉长到 60 秒——
        // 那种情况下扫网只为「账号下面又冒出别的设备」，没必要每 10 秒折腾一遍
        let mut gap = Duration::from_secs(10);
        if !last.trim().is_empty() {
            match probe_ident(&sh, &last) {
                Some((true, _, tid)) if dev_auto_on(&sh, &tid) => {
                    log(&format!("[auto] 探到上次那台还在 {last}，自动连接"));
                    connect_ip(&sh, &last);
                    sh.auto_busy.store(false, Ordering::Relaxed);
                    return;
                }
                Some((true, _, tid)) => {
                    // 这台在列表里被单独关掉了自动连接：跳过它，接着找账号下别的设备
                    log(&format!("[auto] {last}（{tid}）关着自动连接，换别的设备"));
                    gap = Duration::from_secs(60);
                }
                _ => log(&format!("[auto] 上次的地址 {last} 没应答")),
            }
        }
        let due = {
            let mut at = sh.auto_scan_at.lock().unwrap();
            let due = match *at {
                Some(t) => t.elapsed() >= gap,
                None => true,
            };
            if due {
                *at = Some(std::time::Instant::now());
            }
            due
        };
        sh.auto_busy.store(false, Ordering::Relaxed);
        if due {
            // 扫到就由 scan_lan 收尾那一小段发起连接
            scan_lan(sh);
        }
    });
}

/// 点了列表里某台设备的「连接」：把地址交给主循环去预握手
pub fn connect_ip(sh: &Arc<Shared>, ip: &str) {
    *sh.token.lock().unwrap() = String::new();
    *sh.ip.lock().unwrap() = ip.to_string();
    sh.set_state(1, &format!("正在连接 {ip}…"));
}

/// 挂断当前会话，停在未连接页：不自动出码、也不自动去敲手机，等用户选入口。/// 电脑端点「断开」和手机侧主动断开都走这里，两边行为保持一致。
fn detach_idle(sh: &Arc<Shared>, msg: &str) {
    *sh.ip.lock().unwrap() = String::new();
    *sh.token.lock().unwrap() = String::new();
    // 连接没了，接力能力状态跟着清掉
    sh.relay_clip.store(false, Ordering::Relaxed);
    sh.relay_brower.store(false, Ordering::Relaxed);
    sh.feat_clip.store(false, Ordering::Relaxed);
    sh.feat_brower.store(false, Ordering::Relaxed);
    // 断开只是连接状态，左侧设备卡会回到「扫码后连接」，状态栏不重复说
    sh.set_state(0, msg);
}

pub fn spawn(sh: Arc<Shared>) {
    // 剪贴板是双向的：这条线程盯电脑这边的剪贴板，变了自己推给手机
    spawn_clip_watch(Arc::clone(&sh));
    std::thread::spawn(move || {
        while !sh.stop.load(Ordering::Relaxed) {
            if sh.want_pair.swap(false, Ordering::Relaxed) {
                do_pair(&sh);
                continue;
            }
            // 空闲态点了“断开”：停在未连接页
            if sh.want_drop.swap(false, Ordering::Relaxed) {
                detach_idle(&sh, "已断开连接");
                continue;
            }
            let (ip, mut token) = sh.snapshot();
            if ip.is_empty() {
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
            // 手上没有会话 token 时，先向手机的 10191 要一次许可，拿到新 token 再建 WS。
            // 扫码进来的 token 是现成的，直接跳过这一步。
            if token.is_empty() {
                sh.set_state(1, &format!("正在连接 {}…", sh.display_name()));
                // 新一轮连接开始，先把上一轮的失败提示清掉
            
                match handshake(&sh, &ip) {
                    Ok(t) => {
                        log(&format!("[hs] 手机允许连接，token={}…", &t[..8]));
                        *sh.token.lock().unwrap() = t.clone();
                        token = t;
                        // 走的是 10191 预握手，手机侧把这台电脑记成同一局域网直连
                        sh.pair_mode.store(true, Ordering::Relaxed);
                    }
                    Err(e) => {
                        log(&format!("[hs] 预握手失败: {e}"));
                        // 手机关了屏、IP 换了、人不在家，都是「连不上」，连不上就是连不上：
                        // 不再去扫网段试别的地址——那会把同网段别人的手机当成目标，
                        // 对方手机上无缘无故弹一次连接请求
                        if let Some(why) = e.strip_prefix("拒绝|") {
                            // 手机上明确点了拒绝：跟用户在本机点「断开」同等待遇，
                            // 本次启动期间不再自动去连（只有重启才恢复）
                            sh.user_off.store(true, Ordering::Relaxed);
                            log("[auto] 手机拒绝了连接，本次启动期间不再自动连接");
                            *sh.ip.lock().unwrap() = String::new();
                            sh.set_state(3, why);
                            std::thread::sleep(Duration::from_millis(300));
                            continue;
                        }
                        // 手机可能换了 IP（DHCP 重分配/从别处回家），这一步只问自己账号
                        // 绑定的设备地址，不会碰别人
                        let sid = sh.sid.lock().map(|s| s.clone()).unwrap_or_default();
                        let mut moved = false;
                        if !sid.is_empty() {
                            if let Some(nip) = fetch_ip(&sid) {
                                let old = sh.ip.lock().map(|s| s.clone()).unwrap_or_default();
                                if !nip.is_empty() && nip != old {
                                    log(&format!("[hs] 手机地址变了: {old} -> {nip}"));
                                    *sh.ip.lock().unwrap() = nip;
                                    moved = true;
                                }
                            }
                        }
                        if moved {
                            continue;
                        }
                        // 自动连接的前提还在（账号登着、开关开着、没手动断开、网络通）：
                        // 手机多半只是还没回到网上，退避扫网重新认领，不落「连不上」的终态
                        if auto_wanted(&sh) && !sh.stop.load(Ordering::Relaxed) {
                            log(&format!("[auto] 预握手没连上（{e}），进入自动重连"));
                            auto_claim(&sh);
                            continue;
                        }
                        let name = sh.display_name();
                        *sh.ip.lock().unwrap() = String::new();
                        let why = format!("连不上 {name}：{e}");
                        sh.set_state(3, &why);
                        std::thread::sleep(Duration::from_millis(300));
                        continue;
                    }
                }
            }
            log(&format!("[ws] 尝试连接 {ip}"));
            match ws_connect(&ip, &token) {
                Ok(io) => {
                    log("[ws] 握手成功，开始保活");
                    AUTO_TRIES.store(0, Ordering::Relaxed);
                    sh.set_state(2, "已连接");
                    sh.remember(&ip);
                    // 告诉手机本机名字，手机界面上的电脑名就取这里
                    if let Ok(mut q) = sh.outbox.lock() {
                        // 先声明能力，再报身份，官方的顺序也是这样
                        q.push(pc_config(&sh));
                        q.push(shadow_like(&sh, &ip));
                        q.push(shadow_ready());
                        // relay 真的连上（手机挂在 8904）才报 1；否则报 0，手机就不往这条通道推图片
                        // 先报 0 再报真实状态：手机收到「relay 掉线」才会重建 8904，
                        // 不然它会一直认为上次那条连接还活着，再也不来连
                        q.push("RELAY_CONNECT_STATUS:0".to_string());
                        let live = RELAY_LIVE.load(Ordering::Relaxed);
                        RELAY_TOLD.store(live, Ordering::Relaxed);
                        q.push(if live {
                            "RELAY_CONNECT_STATUS:1".to_string()
                        } else {
                            "RELAY_CONNECT_STATUS:0".to_string()
                        });
                    }
                    sh.relay_brower.store(false, Ordering::Relaxed);
                    sh.relay_clip.store(false, Ordering::Relaxed);
                    sh.feat_clip.store(false, Ordering::Relaxed);
                    sh.feat_brower.store(false, Ordering::Relaxed);
                    ws_keepalive(&sh, io);
                    // 用户主动点了“断开连接”：和手机侧断开一样，停在未连接页
                    if sh.want_drop.swap(false, Ordering::Relaxed) {
                        log("[ws] 用户主动断开，停在未连接页");
                        detach_idle(&sh, "已断开连接");
                        continue;
                    }
                    // 手机侧断开（切 Wi-Fi、锁屏、走出信号）：停在未连接页
                    let name = sh.display_name();
                    log(&format!("[ws] {name} 断开了连接，停在未连接页"));
                    detach_idle(&sh, &format!("{name} 断开了连接"));
                    // 「自动连接同账号设备」开着并且已登录：断线后重新扫网认领，而不是死敲旧 IP
                    if auto_allowed(&sh) {
                        auto_claim(&sh);
                    }
                }
                Err(e) => {
                    log(&format!("[ws] 连接失败: {e}"));
                    // 这个 token 没能建起会话，别留着下次瞎试
                    *sh.token.lock().unwrap() = String::new();
                    // 手机可能换了 IP（DHCP 续租/路由器重分配），用 sid 再问一次地址
                    let sid = sh.sid.lock().map(|s| s.clone()).unwrap_or_default();
                    if !sid.is_empty() {
                        if let Some(newip) = fetch_ip(&sid) {
                            let old = sh.ip.lock().map(|s| s.clone()).unwrap_or_default();
                            if newip != old {
                                log(&format!("[ws] 手机地址变了: {old} -> {newip}"));
                                *sh.ip.lock().unwrap() = newip.clone();
                                sh.set_state(1, &format!("正在连接 {}…", sh.display_name()));
                                continue;
                            }
                        }
                    }
                    // 自动连接开着：手机多半只是还没回到网上，不落「连不上」的终态，
                    // 退避后再扫网认领；用户点断开或关掉开关就立刻停
                    if auto_allowed(&sh) && !sh.stop.load(Ordering::Relaxed) {
                        log(&format!("[auto] 本次没连上（{e}），进入自动重连"));
                        auto_claim(&sh);
                        continue;
                    }
                    // 连不上就停下，等用户再点一次，不去敲网段里别的设备
                    let name = sh.display_name();
                    *sh.ip.lock().unwrap() = String::new();
                    let why = format!("连不上 {name}：{e}");
                    // set_state 里会把「连不上 X」原样写进状态栏，这里不用再说一次
                    sh.set_state(3, &why);
                    std::thread::sleep(Duration::from_millis(300));
                }
            }
        }
    });
}

// ---------------- 传文件 ----------------

fn phone_request(
    ip: &str,
    token: &str,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    content_type: Option<&str>,
    chunked: bool,
) -> Result<Resp, String> {
    let addr = resolve(ip, 10380)?;
    let mut io = tls(ip, addr, Duration::from_secs(20))?;
    let host = format!("{ip}:10380");
    let mut headers = vec![
        ("newToken", token.to_string()),
        ("X-ES-HTTP-VERSION", "1".to_string()),
    ];
    if let Some(ct) = content_type {
        headers.push(("Content-Type", ct.to_string()));
    }
    http_round(&mut io, method, path, &host, &headers, body, chunked)
}

// ---------------- 通知图标 ----------------

/// 通知图标的缓存目录。**不主动创建**：只有真从手机取到一张新图要落盘时才建。
/// 设置 → 设备互联里能看到它有几张、能一键清空
///
/// 目录名用 ASCII 的 `iconcache`：系统通知按 file URI 去读这张图，路径里带中文
/// 会有读不到的风险，界面上该写「图标缓存」的地方照写中文。
pub fn icon_cache_dir() -> std::path::PathBuf {
    data_dir().join("iconcache")
}

/// 缓存文件名：包名 + 标题的哈希。
///
/// 手机上这张图是按「当前那条通知」给的——同一个微信，这次是甲的群头像、下次是乙的头像，
/// 所以不能只按包名存一张，否则换个群还是老图。加上标题哈希，同一个人/同一个群复用一张，
/// 不同会话各有各的。
fn icon_key(pkg: &str, title: &str) -> String {
    let p: String = pkg
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '_')
        .take(40)
        .collect();
    let mut h: u32 = 0x811c_9dc5;
    for b in title.as_bytes() {
        h ^= *b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    if p.is_empty() {
        format!("{h:08x}.png")
    } else {
        format!("{p}_{h:08x}.png")
    }
}

/// PNG / JPEG 认个开头，防止把错误页当图存下去
fn is_image(b: &[u8]) -> bool {
    (b.len() > 8 && &b[..8] == b"\x89PNG\r\n\x1a\n")
        || (b.len() > 3 && b[0] == 0xFF && b[1] == 0xD8 && b[2] == 0xFF)
}

/// 取图上用：手机给图很快，3 秒不回来就当没有，不能让通知一直不弹
fn phone_get(ip: &str, token: &str, path: &str) -> Result<Vec<u8>, String> {
    let addr = resolve(ip, 10380)?;
    let mut io = tls(ip, addr, Duration::from_secs(3))?;
    let host = format!("{ip}:10380");
    let headers = vec![
        ("newToken", token.to_string()),
        ("X-ES-HTTP-VERSION", "1".to_string()),
    ];
    let r = http_round(&mut io, "GET", path, &host, &headers, None, false)?;
    if r.status != 200 || r.body.is_empty() {
        return Err(format!("HTTP {}", r.status));
    }
    Ok(r.body)
}

/// 手机上这条通知左边那张图（群就是群头像、单聊是对方头像、系统应用是应用图标）。
///
/// 官方 `receiveTuoGuanMessage` 里就是 `GET {baseUrl}/pc/get_notification_icon?package_name=…`，
/// 拿到一张图存本地再挂到通知上；拉不到才回落到应用图标。这里照做，多一层按
/// 「包名 + 标题」的缓存，同一个会话反复来通知就不用每次都找手机要。
fn notify_icon(sh: &Arc<Shared>, pkg: &str, title: &str) -> String {
    let pkg = pkg.trim();
    if pkg.is_empty() {
        return String::new();
    }
    let dir = icon_cache_dir();
    let path = dir.join(icon_key(pkg, title));
    // 有缓存先用缓存：七天当新鲜期，群头像改过的去设置里点「清空」就重取
    if path.is_file() {
        let fresh = std::fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .map(|d| d.as_secs() < 7 * 24 * 3600)
            .unwrap_or(false);
        if fresh {
            return path.display().to_string();
        }
    }
    let old = || {
        if path.is_file() {
            path.display().to_string()
        } else {
            String::new()
        }
    };
    let (ip, token) = sh.snapshot();
    if ip.is_empty() || token.is_empty() {
        log("[noti] 没连手机，这条通知左侧用应用图标");
        return old();
    }
    let q = format!("/pc/get_notification_icon?package_name={pkg}");
    match phone_get(&ip, &token, &q) {
        Ok(b) if is_image(&b) => {
            if std::fs::create_dir_all(&dir).is_err() {
                log("[noti] 图标缓存目录建不出来，这条通知左侧用应用图标");
                return old();
            }
            if let Err(e) = std::fs::write(&path, &b) {
                log(&format!("[noti] 图标写不进缓存：{e}"));
                return old();
            }
            prune_icons(&dir);
            log(&format!("[noti] 取到通知图标 {} 字节", b.len()));
            path.display().to_string()
        }
        Ok(b) => {
            log(&format!("[noti] 手机回的不是图片（{} 字节），用旧缓存或应用图标", b.len()));
            old()
        }
        Err(e) => {
            log(&format!("[noti] 取通知图标失败：{e}"));
            old()
        }
    }
}

/// 缓存只留最近 60 张，别让它无边上长
fn prune_icons(dir: &std::path::Path) -> usize {
    let mut files: Vec<(std::time::SystemTime, std::path::PathBuf)> = match std::fs::read_dir(dir) {
        Ok(it) => it
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().map(|x| x == "png").unwrap_or(false))
            .filter_map(|e| {
                let t = e.metadata().ok()?.modified().ok()?;
                Some((t, e.path()))
            })
            .collect(),
        Err(_) => return 0,
    };
    if files.len() <= 60 {
        return 0;
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let drop_n = files.len() - 60;
    let mut n = 0;
    for (_, p) in files.iter().take(drop_n) {
        if std::fs::remove_file(p).is_ok() {
            n += 1;
        }
    }
    n
}

/// 设置页用：现在缓存了几张、占多少字节。目录不存在就是 0 / 0
pub fn icon_cache_stat() -> (usize, u64) {
    let mut n = 0usize;
    let mut bytes = 0u64;
    if let Ok(it) = std::fs::read_dir(icon_cache_dir()) {
        for e in it.filter_map(|e| e.ok()) {
            if e.path().extension().map(|x| x == "png").unwrap_or(false) {
                n += 1;
                bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    (n, bytes)
}

/// 设置页的「清空」：删掉缓存的图。删空了连目录一起撤掉，
/// 回到「程序目录里根本没有这个文件夹」的样子。返回清掉几张
pub fn clear_icon_cache() -> usize {
    let dir = icon_cache_dir();
    let mut n = 0;
    if let Ok(it) = std::fs::read_dir(&dir) {
        for e in it.filter_map(|e| e.ok()) {
            if e.path().extension().map(|x| x == "png").unwrap_or(false)
                && std::fs::remove_file(e.path()).is_ok()
            {
                n += 1;
            }
        }
    }
    let _ = std::fs::remove_dir(&dir);
    n
}


// ---------------- 配置 ----------------

#[derive(Clone)]
pub struct Config {
    pub mac: String,
    pub device: String,
    /// 显示在手机上的电脑名（二维码里的 d=）
    pub name: String,
    pub phone_dir: String,
    pub recv_dir: String,
    /// 手机端卡片上可能用来拼名字的账号信息（非登录态，仅展示用）
    pub account_open_id: String,
    pub account_name: String,
    /// 登录态：passport 扫码登录拿到的长期 token 与头像
    pub account_token: String,
    pub account_avatar: String,
    /// 允许启动时自动连接同账号设备。未登录时这个开关不起作用
    pub auto_connect: bool,
    /// 设备级「自动连接」关掉的设备：存设备的 `target_id`（设备级标识，不随 IP 变）。
    /// 只影响列在这里的那几台，别的设备仍按 `auto_connect` 这个全局开关走
    pub auto_off: Vec<String>,
    /// 试免确认连接（connectType 2）。官方这条要 sign，手机侧没 sign 会回 connect_status:false，
    /// 默认关；开着就是把朋友手机那条路试通，失败照样回落到弹窗确认
    pub no_confirm: bool,
    /// 上次连上的手机：地址和设备名。会话 token 不落盘——每次连接现取
    pub last_ip: String,
    pub last_name: String,
    /// 界面基准字号（号）：14 是默认，界面上其他文字都按 font/FONT_BASE 等比缩放
    pub font: f32,
}

/// 界面基准字号的 1.0 倍基准值，缩放比按它算
pub const FONT_BASE: f32 = 12.0;

/// 新装/没配过时的界面字号。调到 14 是因为 12 号在这个界面偏小
pub const FONT_DEFAULT: f32 = 14.0;

pub fn data_dir() -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

/// 电脑名默认取本机主机名（官方客户端也是发这个）
pub fn default_name() -> String {
    use windows_sys::Win32::System::WindowsProgramming::GetComputerNameW;
    unsafe {
        let mut buf = [0u16; 64];
        let mut n = buf.len() as u32;
        if GetComputerNameW(buf.as_mut_ptr(), &mut n) != 0 && n > 0 {
            let s = String::from_utf16_lossy(&buf[..n as usize]);
            if !s.trim().is_empty() {
                return s;
            }
        }
    }
    std::env::var("COMPUTERNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Vdrop".to_string())
}

/// 诊断用：本机连这台手机会走哪块网卡，返回（网络连接名, 网卡硬件名, 本机 IP）。
/// 没连手机时按默认路由探一块，就是程序平时会用的那块
pub fn lan_iface(remote: &str) -> (String, String, String) {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
    };
    let ip = if remote.is_empty() {
        std::net::UdpSocket::bind("0.0.0.0:0")
            .ok()
            .and_then(|s| {
                // UDP connect 不发包，只让系统按路由表选好源地址
                s.connect(("223.5.5.5", 53)).ok()?;
                s.local_addr().ok()
            })
            .map(|a| a.ip().to_string())
            .unwrap_or_default()
    } else {
        local_ip(remote)
    };
    if ip.is_empty() {
        return (String::new(), String::new(), String::new());
    }
    let want = ip.parse::<std::net::Ipv4Addr>().ok().map(|a| a.octets());
    unsafe {
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut size: u32 = 16 * 1024;
        let mut buf = vec![0u8; size as usize];
        let mut rc = GetAdaptersAddresses(
            2,
            flags,
            std::ptr::null(),
            buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
            &mut size,
        );
        if rc == 111 {
            buf = vec![0u8; size as usize];
            rc = GetAdaptersAddresses(
                2,
                flags,
                std::ptr::null(),
                buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut size,
            );
        }
        if rc != 0 {
            return (String::new(), String::new(), ip);
        }
        // SOCKADDR_IN 前 2 字节是 family，接下来 2 字节端口，再 4 字节就是 IPv4
        let read_w = |p: *const u16| -> String {
            if p.is_null() {
                return String::new();
            }
            let mut n = 0usize;
            while *p.add(n) != 0 {
                n += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
        };
        let mut p = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !p.is_null() {
            let a = &*p;
            let mut u = a.FirstUnicastAddress;
            while !u.is_null() {
                let uc = &*u;
                let sa = uc.Address.lpSockaddr as *const u8;
                if !sa.is_null() && *(sa as *const u16) == 2 {
                    let oct = [*sa.add(4), *sa.add(5), *sa.add(6), *sa.add(7)];
                    if Some(oct) == want {
                        let friendly = read_w(a.FriendlyName);
                        let desc = read_w(a.Description);
                        return (friendly, desc, ip);
                    }
                }
                u = uc.Next;
            }
            p = a.Next;
        }
    }
    (String::new(), String::new(), ip)
}

/// 本机蓝牙网卡地址（12 位大写十六进制）。
/// 官方二维码里的 mac= 就是它，手机拿这个地址做 BLE 预连接取设备名。
pub fn detect_bt_mac() -> Option<String> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
    };
    unsafe {
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut size: u32 = 16 * 1024;
        let mut buf = vec![0u8; size as usize];
        let mut rc = GetAdaptersAddresses(
            2, // AF_INET
            flags,
            std::ptr::null(),
            buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
            &mut size,
        );
        if rc == 111 {
            buf = vec![0u8; size as usize];
            rc = GetAdaptersAddresses(
                2,
                flags,
                std::ptr::null(),
                buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut size,
            );
        }
        if rc != 0 {
            return None;
        }
        let mut p = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        let mut bt: Option<String> = None;
        let mut any: Option<String> = None;
        while !p.is_null() {
            let a = &*p;
            if a.PhysicalAddressLength == 6 {
                let mac: String = a.PhysicalAddress[..6]
                    .iter()
                    .map(|b| format!("{b:02X}"))
                    .collect();
                let desc = if a.Description.is_null() {
                    String::new()
                } else {
                    let mut n = 0usize;
                    while *a.Description.add(n) != 0 {
                        n += 1;
                    }
                    String::from_utf16_lossy(std::slice::from_raw_parts(a.Description, n))
                };
                let d = desc.to_lowercase();
                if bt.is_none() && (d.contains("bluetooth") || d.contains("蓝牙")) {
                    bt = Some(mac.clone());
                }
                if any.is_none() {
                    any = Some(mac);
                }
            }
            p = a.Next;
        }
        bt.or(any)
    }
}

/// 读出所有本机网卡 MAC，用来判断配置里的旧值是否还有效
fn local_macs() -> Vec<String> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
    };
    unsafe {
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut size: u32 = 16 * 1024;
        let mut buf = vec![0u8; size as usize];
        let mut rc = GetAdaptersAddresses(
            2,
            flags,
            std::ptr::null(),
            buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
            &mut size,
        );
        if rc == 111 {
            buf = vec![0u8; size as usize];
            rc = GetAdaptersAddresses(
                2,
                flags,
                std::ptr::null(),
                buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut size,
            );
        }
        let mut out = Vec::new();
        if rc != 0 {
            return out;
        }
        let mut p = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !p.is_null() {
            let a = &*p;
            if a.PhysicalAddressLength == 6 {
                out.push(
                    a.PhysicalAddress[..6]
                        .iter()
                        .map(|b| format!("{b:02X}"))
                        .collect::<String>(),
                );
            }
            p = a.Next;
        }
        out
    }
}

impl Config {
    pub fn load() -> Self {
        let mut c = Config {
            mac: "3EB2D1697555".to_string(),
            device: String::new(),
            name: default_name(),
            phone_dir: DEFAULT_PHONE_DIR.to_string(),
            recv_dir: String::new(),
            account_open_id: String::new(),
            account_name: String::new(),
            account_token: String::new(),
            account_avatar: String::new(),
            auto_connect: false,
            auto_off: Vec::new(),
            no_confirm: false,
            last_ip: String::new(),
            last_name: String::new(),
            font: FONT_DEFAULT,
        };
        let mut need_save = false;
        if let Ok(s) = std::fs::read_to_string(data_dir().join("config.json")) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) {
                // 老版本配置里没有 name/recvDir，补上让配置自解释
                if v.get("name").is_none() || v.get("recvDir").is_none() {
                    need_save = true;
                }
                if v.get("name").and_then(|x| x.as_str()).map(|x| x.trim().is_empty()).unwrap_or(false) {
                    need_save = true;
                }
                // 允许空值：留空 = 故意不下发 mac
                if let Some(x) = v.get("mac").and_then(|x| x.as_str()) {
                    c.mac = x.to_string();
                }
                if let Some(x) = v.get("device").and_then(|x| x.as_str()) {
                    if !x.is_empty() {
                        c.device = x.to_string();
                    }
                }
                if let Some(x) = v.get("phoneDir").and_then(|x| x.as_str()) {
                    if !x.is_empty() {
                        c.phone_dir = x.to_string();
                    }
                }
                if let Some(x) = v.get("recvDir").and_then(|x| x.as_str()) {
                    c.recv_dir = x.to_string();
                }
                if let Some(x) = v.get("name").and_then(|x| x.as_str()) {
                    if !x.trim().is_empty() {
                        c.name = x.to_string();
                    }
                }
                if let Some(x) = v.get("accountOpenId").and_then(|x| x.as_str()) {
                    c.account_open_id = x.to_string();
                }
                if let Some(x) = v.get("accountName").and_then(|x| x.as_str()) {
                    c.account_name = x.to_string();
                }
                if let Some(x) = v.get("accountToken").and_then(|x| x.as_str()) {
                    c.account_token = x.to_string();
                }
                if let Some(x) = v.get("accountAvatar").and_then(|x| x.as_str()) {
                    c.account_avatar = x.to_string();
                }
                if let Some(x) = v.get("autoConnect").and_then(|x| x.as_bool()) {
                    c.auto_connect = x;
                }
                if let Some(arr) = v.get("autoOffTids").and_then(|x| x.as_array()) {
                    c.auto_off = arr
                        .iter()
                        .filter_map(|x| x.as_str())
                        .map(|x| x.to_string())
                        .collect();
                }
                if let Some(x) = v.get("noConfirm").and_then(|x| x.as_bool()) {
                    c.no_confirm = x;
                }
                if let Some(x) = v.get("lastIp").and_then(|x| x.as_str()) {
                    c.last_ip = x.to_string();
                }
                if let Some(x) = v.get("lastName").and_then(|x| x.as_str()) {
                    c.last_name = x.to_string();
                }
                if let Some(x) = v.get("font").and_then(|x| x.as_f64()) {
                    let f = x as f32;
                    // 老配置里存的是倍率（1.12 这种），换算成字号再沿用，观感不变
                    let f = if f < 4.0 { f * FONT_BASE } else { f };
                    if (FONT_BASE * 0.75..=FONT_BASE * 1.80).contains(&f) {
                        c.font = f;
                    }
                }
            }
        }
        if c.device.is_empty() {
            c.device = format!("vd7k2m{}", id_hex(19));
            need_save = true;
        }
        // mac 用本机真实网卡地址（优先蓝牙），配置里的旧值对不上就替换；
        // 配置里留空表示故意不下发 mac，不要自动填回去
        if !c.mac.trim().is_empty() {
            if let Some(m) = detect_bt_mac() {
                let known = local_macs();
                if !known.iter().any(|x| x.eq_ignore_ascii_case(&c.mac)) {
                    log(&format!("[cfg] mac {} 不在本机网卡里，改用 {}", c.mac, m));
                    c.mac = m;
                    need_save = true;
                }
            }
        }
        if need_save {
            c.save();
        }
        c
    }

    pub fn save(&self) {
        let v = serde_json::json!({
            "mac": self.mac,
            "device": self.device,
            "name": self.name,
            "phoneDir": self.phone_dir,
            "recvDir": self.recv_dir,
            "accountOpenId": self.account_open_id,
            "accountName": self.account_name,
            "accountToken": self.account_token,
            "accountAvatar": self.account_avatar,
            "autoConnect": self.auto_connect,
            "autoOffTids": self.auto_off,
            "noConfirm": self.no_confirm,
            "lastIp": self.last_ip,
            "lastName": self.last_name,
            "font": ((self.font * 10.0).round() / 10.0),
        });
        let _ = std::fs::write(
            data_dir().join("config.json"),
            serde_json::to_string_pretty(&v).unwrap_or_default(),
        );
    }
}

// ---------------- 手机目录 ----------------

/// 列出一层子目录，返回 (名字, 绝对路径)
pub fn list_dirs(sh: &Arc<Shared>, path: &str) -> Result<Vec<(String, String)>, String> {
    let (ip, token) = sh.snapshot();
    if ip.is_empty() || token.is_empty() {
        return Err("还没连接手机".into());
    }
    let body = serde_json::json!({
        "category": "",
        "data": path,
        "fileCount": 0,
        "sortCondition": 0,
        "groupBy": 0,
        "type": "REQUEST_POSTS_FILELIST",
        "pageIndex": 0,
        "pageNumber": 200,
        "firstFlag": false,
    })
    .to_string();
    let r = phone_request(
        &ip,
        &token,
        "POST",
        "/pc_file_manager/channel",
        Some(body.as_bytes()),
        Some("application/json"),
        false,
    )?;
    if r.status != 200 {
        return Err(format!("列目录失败 HTTP {}", r.status));
    }
    let v: serde_json::Value =
        serde_json::from_slice(&r.body).map_err(|e| format!("返回解析失败: {e}"))?;
    let mut out = Vec::new();
    if let Some(list) = v.get("dataList").and_then(|x| x.as_array()) {
        for item in list {
            if item.get("isDirectory").and_then(|x| x.as_bool()) != Some(true) {
                continue;
            }
            let name = item
                .get("fileName")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let full = item
                .get("savePath")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            if !name.is_empty() && !full.is_empty() {
                out.push((name, full));
            }
        }
    }
    out.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    Ok(out)
}

pub fn parent_of(path: &str) -> String {
    let p = path.trim_end_matches('/');
    match p.rfind('/') {
        Some(0) => "/".to_string(),
        Some(i) => p[..i].to_string(),
        None => "/".to_string(),
    }
}

// ---------------- 手机 → 电脑 ----------------
//
// 手机在 WS 上推一条 FILE_TRANS_TAG: 消息（里面是文件路径和大小），
// 电脑收到后自己调 /pc_file_manager/download_info + /download 把 tar 拉回来。

pub fn recv_dir() -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("接收")))
        .unwrap_or_else(|| std::path::PathBuf::from("接收"))
}

#[derive(Clone)]
pub struct Incoming {
    pub path: String,
    pub name: String,
    pub size: u64,
}

fn collect_files(v: &serde_json::Value, out: &mut Vec<Incoming>) {
    match v {
        serde_json::Value::Object(m) => {
            let p = m
                .get("path")
                .and_then(|x| x.as_str())
                .or_else(|| m.get("filePath").and_then(|x| x.as_str()));
            if let Some(p) = p {
                if p.starts_with('/') {
                    let name = m
                        .get("fileName")
                        .and_then(|x| x.as_str())
                        .map(String::from)
                        .or_else(|| p.rsplit('/').next().map(String::from))
                        .unwrap_or_default();
                    let size = m.get("fileSize").and_then(|x| x.as_u64()).unwrap_or(0);
                    out.push(Incoming {
                        path: p.to_string(),
                        name,
                        size,
                    });
                }
            }
            for (_, vv) in m {
                collect_files(vv, out);
            }
        }
        serde_json::Value::Array(a) => {
            for x in a {
                collect_files(x, out);
            }
        }
        _ => {}
    }
}

/// 从 WS 文本帧里挖出手机要传的文件列表
pub fn parse_incoming(text: &str) -> Vec<Incoming> {
    let mut out = Vec::new();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(text) {
        collect_files(&v, &mut out);
    }
    if out.is_empty() {
        // 消息可能带前缀，从第一个括号处再试一次
        if let Some(i) = text.find(['[', '{']) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text[i..]) {
                collect_files(&v, &mut out);
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|i| seen.insert(i.path.clone()));
    out
}

fn safe_name(name: &str, index: usize) -> String {
    let base = name.rsplit('/').next().unwrap_or(name).trim();
    let base = if base.is_empty() {
        format!("文件_{index}")
    } else {
        base.to_string()
    };
    base.chars()
        .map(|c| if c == '\\' || c == ':' || c == '*' || c == '?' || c == '"' || c == '<' || c == '>' || c == '|' {
            '_'
        } else {
            c
        })
        .collect()
}

pub fn pull(sh: &Arc<Shared>, items: &[Incoming]) -> Result<String, String> {
    let id = uuid();
    let r = pull_inner(sh, items, &id);
    // 手机在等这条回执，收不到就卡在 99%
    let ok = r.is_ok();
    let msg = serde_json::json!({
        "successCount": if ok { items.len().max(1) } else { 0 },
        "id": id,
    });
    let cmd = if ok { "TRANS_FILE_SUCCESS:" } else { "TRANS_FILE_FAIL:" };
    sh.outbox.lock().unwrap().push(format!("{cmd}{msg}"));
    r
}

fn pull_inner(sh: &Arc<Shared>, items: &[Incoming], id: &str) -> Result<String, String> {
    let (ip, token) = sh.snapshot();
    if ip.is_empty() || token.is_empty() {
        return Err("还没连接手机".into());
    }
    let total: u64 = items.iter().map(|i| i.size).sum();
    let list: Vec<String> = items.iter().map(|i| i.path.clone()).collect();
    let body = serde_json::json!({
        "downloadList": list,
        "type": "FROM_PC_FILE_MANAGER",
        "total": total,
    })
    .to_string();
    let t0 = std::time::Instant::now();
    log(&format!("[recv] 登记 {} 个文件，共 {} 字节", items.len(), total));

    let r1 = phone_request(
        &ip,
        &token,
        "POST",
        &format!("/pc_file_manager/download_info?id={id}"),
        Some(body.as_bytes()),
        Some("application/json"),
        false,
    )?;
    log(&format!(
        "[recv] 登记返回 {} {} ({}ms)",
        r1.status,
        String::from_utf8_lossy(&r1.body).chars().take(200).collect::<String>(),
        t0.elapsed().as_millis()
    ));

    let r2 = phone_request(
        &ip,
        &token,
        "GET",
        &format!("/pc_file_manager/download?id={id}"),
        None,
        None,
        false,
    )?;
    log(&format!(
        "[recv] 下载返回 {}，{} 字节 ({}ms)",
        r2.status,
        r2.body.len(),
        t0.elapsed().as_millis()
    ));
    if r2.status != 200 {
        return Err(format!("下载失败 HTTP {}", r2.status));
    }

    let files = crate::tar::parse(&r2.body);
    let dir = {
        let custom = sh.cfg.lock().map(|c| c.recv_dir.clone()).unwrap_or_default();
        if custom.trim().is_empty() {
            recv_dir()
        } else {
            std::path::PathBuf::from(custom)
        }
    };
    std::fs::create_dir_all(&dir).map_err(|e| format!("建目录失败: {e}"))?;
    let mut saved = 0usize;
    for (idx, (name, data)) in files.iter().enumerate() {
        let fname = safe_name(name, idx);
        let mut target = dir.join(&fname);
        let mut n = 1;
        while target.exists() {
            let stem = fname
                .rsplit_once('.')
                .map(|(a, b)| (a.to_string(), format!(".{b}")))
                .unwrap_or((fname.clone(), String::new()));
            target = dir.join(format!("{}({n}){}", stem.0, stem.1));
            n += 1;
        }
        std::fs::write(&target, data).map_err(|e| format!("写 {} 失败: {e}", target.display()))?;
        // 手机「分享」一段文字过来时就是一个 txt，别当文件处理
        // 只认手机那边「文本分享」产生的这个文件名，免得用户真传的 txt 文档被塞进剪贴板
        let text_share = relay_text(&fname, data)
            .filter(|_| fname.contains("文本分享"))
            .map(|t| handle_share_text(sh, &t))
            .unwrap_or(false);
        // 落的文件本身也要进「文件传输」页的「最近传输」，否则只有接收目录里多了个文件、
        // 那一栏还是「还没有传过文件」。界面每轮取走，自己补进列表（状态显示「已接收」）
        if !text_share {
            if let Ok(mut rows) = sh.recv_rows.lock() {
                rows.push((
                    fname.clone(),
                    data.len() as u64,
                    target.display().to_string(),
                ));
                if rows.len() > 50 {
                    let cut = rows.len() - 50;
                    rows.drain(0..cut);
                }
            }
            sh.dirty.store(true, Ordering::Relaxed);
        }
        saved += 1;
    }
    let bytes: usize = files.iter().map(|f| f.1.len()).sum();
    Ok(format!(
        "已接收 {} 个文件，共 {}",
        saved.max(1),
        human_size(bytes as u64)
    ))
}

/// 手机上「分享 → 办公助手」一段文字（比如浏览器里的链接）时，落过来的是个 txt，
/// 里面只有那段文字。这种不是真的文件，按接力内容处理。
fn relay_text(name: &str, data: &[u8]) -> Option<String> {
    if data.len() > 256 * 1024 {
        return None;
    }
    if !name.to_ascii_lowercase().ends_with(".txt") {
        return None;
    }
    let s = String::from_utf8_lossy(data).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// 整段就是一个网页链接（中间没有空白）
#[allow(dead_code)]
fn as_link(text: &str) -> Option<String> {
    if text.len() > 4096 || text.chars().any(|c| c.is_whitespace()) {
        return None;
    }
    if text.starts_with("http://") || text.starts_with("https://") {
        Some(text.to_string())
    } else {
        None
    }
}

/// 把文字放进 Windows 剪贴板（CF_UNICODETEXT）
fn set_clipboard(text: &str) -> bool {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * 2;
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return false;
        }
        EmptyClipboard();
        let h = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if h.is_null() {
            CloseClipboard();
            return false;
        }
        let p = GlobalLock(h) as *mut u16;
        if p.is_null() {
            CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
        GlobalUnlock(h);
        let ok = !SetClipboardData(CF_UNICODETEXT as u32, h).is_null();
        CloseClipboard();
        ok
    }
}

/// 手机「分享」一段文字过来时（落成一个 txt）就是文字接力：
/// 内容进电脑剪贴板，不进「浏览器链接」那一行——链接接力只认自带浏览器推的 browser: 帧
fn handle_share_text(sh: &Arc<Shared>, text: &str) -> bool {
    if set_clipboard(text) {
        // 手机发来的，别再原样推回手机
        if let Ok(mut echo) = sh.clip_echo.lock() {
            *echo = text.to_string();
        }
        log(&format!("[relay] 分享的文字已进剪贴板，{} 字", text.chars().count()));
        let brief: String = text.chars().take(80).collect();
        *sh.last_clip.lock().unwrap() = brief.clone();
        push_hist(sh, 0, 0, brief, text.to_string(), String::new());
        sh.relay_clip.store(true, Ordering::Relaxed);
        say(sh, "手机分享的文字已放进电脑剪贴板", 1);
        return true;
    }
    false
}

/// 收到手机分享就开个线程去拉
fn spawn_pull(sh: &Arc<Shared>, items: Vec<Incoming>) {
    let sh2 = Arc::clone(sh);
    {
        let mut g = sh.st.lock().unwrap();
        g.msg = format!("正在接收 {} 个文件…", items.len());
    }
    std::thread::spawn(move || {
        let r = pull(&sh2, &items);
        let (text, ok) = match r {
            Ok(s) => (s, true),
            Err(e) => (format!("接收失败：{e}"), false),
        };
        log(&format!("[recv] {text}"));
        say(&sh2, &text, if ok { 1 } else { 2 });
        let mut g = sh2.st.lock().unwrap();
        let ip = sh2.ip.lock().unwrap().clone();
        g.msg = if ip.is_empty() {
            "未连接".into()
        } else {
            format!("已连接 {ip}")
        };
    });
}

fn human_size(n: u64) -> String {
    const K: f64 = 1024.0;
    let f = n as f64;
    if f < K {
        format!("{n} 字节")
    } else if f < K * K {
        format!("{:.1} KB", f / K)
    } else if f < K * K * K {
        format!("{:.1} MB", f / (K * K))
    } else {
        format!("{:.2} GB", f / (K * K * K))
    }
}

/// 把一个或多个本地文件推进手机目录
pub fn upload(sh: &Arc<Shared>, files: &[std::path::PathBuf]) -> Result<String, String> {
    let (ip, token) = sh.snapshot();
    if ip.is_empty() || token.is_empty() {
        return Err("还没连接手机".into());
    }
    let dest = sh.phone_dir.lock().unwrap().clone();

    let mut entries = Vec::new();
    for f in files {
        if !f.is_file() {
            return Err(format!("不是文件: {}", f.display()));
        }
        let name = f
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .ok_or_else(|| "文件名异常".to_string())?;
        let data = std::fs::read(f).map_err(|e| format!("读取 {} 失败: {e}", f.display()))?;
        entries.push(crate::tar::Entry { name, data });
    }
    let total: usize = entries.iter().map(|e| e.data.len()).sum();
    let tar = crate::tar::build(&entries);
    log(&format!("[upload] {} 个文件，tar {} 字节，目标 {dest}", entries.len(), tar.len()));

    let id = uuid();
    let t0 = std::time::Instant::now();
    let items: Vec<serde_json::Value> = entries
        .iter()
        .map(|e| {
            serde_json::json!({
                "fileName": e.name,
                "savePath": format!("{dest}"),
            })
        })
        .collect();
    let reg = serde_json::json!({
        "id": id,
        "type": "tar",
        "totalSize": total,
        "totalCount": entries.len(),
        "dropFileItems": items,
    })
    .to_string();

    let r1 = phone_request(
        &ip,
        &token,
        "POST",
        &format!("/pc_file_manager/drop_files_info?id={id}"),
        Some(reg.as_bytes()),
        Some("application/json"),
        false,
    )?;
    if r1.status != 200 {
        return Err(format!("登记失败 HTTP {}", r1.status));
    }
    log(&format!("[upload] 登记完成 {}ms", t0.elapsed().as_millis()));

    let r2 = phone_request(
        &ip,
        &token,
        "POST",
        &format!("/upload/drop_file_to_phone?id={id}&type=tar"),
        Some(&tar),
        None,
        true,
    )?;
    let text = String::from_utf8_lossy(&r2.body).to_string();
    log(&format!(
        "[upload] 返回 {} {} 总耗时 {}ms",
        r2.status,
        text,
        t0.elapsed().as_millis()
    ));
    if r2.status == 200 && text.contains("\"error\":\"success\"") {
        Ok(format!(
            "已发送 {} 个文件，共 {}",
            entries.len(),
            human_size(total as u64)
        ))
    } else {
        Err(format!("上传返回 HTTP {}: {}", r2.status, text))
    }
}

