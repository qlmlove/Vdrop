//! 协议核心：云端配对 → 10380 上的 WebSocket 长连接 → 同一 token 走 HTTPS 传文件。
//!
//! 这个模块不碰界面，只负责和手机说话。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};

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
    /// HH:MM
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
}

#[derive(Default)]
pub struct State {
    /// 0 未连接  1 等待扫码  2 已连接  3 出错
    pub phase: u8,
    pub msg: String,
    pub qr: Option<Qr>,
}

pub struct Shared {
    pub st: Mutex<State>,
    pub token: Mutex<String>,
    pub ip: Mutex<String>,
    pub phone_dir: Mutex<String>,
    pub phone_name: Mutex<String>,
    pub phone_user: Mutex<String>,
    /// 最近一次配对用的 sid，手机换 IP 后靠它重新取地址
    pub sid: Mutex<String>,
    pub cfg: Mutex<Config>,
    /// 界面每轮取一次，取走即清空
    pub notice: Mutex<Option<(String, u8)>>,
    /// 要发到手机 WS 上的文本，由保活线程每圈取走发送
    pub outbox: Mutex<Vec<String>>,
    pub want_pair: AtomicBool,
    /// 用户点了“断开连接”，保活线程看到就主动关闭 WS
    pub want_drop: AtomicBool,
    pub stop: AtomicBool,
    /// 免扫码重连时待尝试的地址（手机换 IP 后由局域网扫描填进来）
    pub resume_q: Mutex<Vec<String>>,
    /// 这一轮重连是否已经扫过局域网，避免每次失败都扫
    pub swept: AtomicBool,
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

impl Shared {
    pub fn new() -> Arc<Self> {
        let cfg = Config::load();
        let phone_dir = cfg.phone_dir.clone();
        // 上次连过的设备只记地址：真正的会话 token 每次由 10191 预握手现取，
        // 老会话讲完就废，不存在“存着下次接着用”这回事
        let last_ip = cfg.last_ip.clone();
        Arc::new(Self {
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
            notice: Mutex::new(None),
            outbox: Mutex::new(Vec::new()),
            want_pair: AtomicBool::new(false),
            want_drop: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            resume_q: Mutex::new(Vec::new()),
            swept: AtomicBool::new(false),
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
        })
    }

    /// 上次的设备还在配置里，就把它的地址拿出来先试一次（token 由预握手现取）
    pub fn resume(&self) -> Option<String> {
        let (ip, name) = {
            let c = self.cfg.lock().unwrap();
            (c.last_ip.clone(), c.last_name.clone())
        };
        if ip.trim().is_empty() {
            return None;
        }
        *self.ip.lock().unwrap() = ip.clone();
        *self.token.lock().unwrap() = String::new();
        self.resume_q.lock().unwrap().clear();
        self.swept.store(false, Ordering::Relaxed);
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
        let mut g = self.st.lock().unwrap();
        g.phase = phase;
        g.msg = msg.to_string();
        if phase != 1 {
            g.qr = None;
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

pub fn log(msg: &str) {
    let p = LOG_PATH.get_or_init(|| {
        let exe = std::env::current_exe().unwrap_or_default();
        exe.parent()
            .map(|d| d.join("Vdrop.log"))
            .unwrap_or_else(|| std::path::PathBuf::from("Vdrop.log"))
    });
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "{}", msg);
    }
}
// ---------------- 云端配对 ----------------

fn gw(method: &str, path: &str, headers: &[(&str, String)], body: Option<&[u8]>) -> Result<Resp, String> {
    let addr = resolve(GATEWAY, 443)?;
    let mut io = tls(GATEWAY, addr, Duration::from_secs(10))?;
    http_round(&mut io, method, path, GATEWAY, headers, body, false)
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
                    0x1 => {
                        let text = String::from_utf8_lossy(&payload).to_string();
                        let brief: String = text.chars().take(2000).collect();
                        log(&format!("[ws] <- {brief}"));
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
                                *sh.notice.lock().unwrap() =
                                    Some(("手机复制的内容已放进剪贴板".into(), 1));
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
                                    *sh.popup.lock().unwrap() = Some(Relay {
                                        kind: 3,
                                        title: if app_name.is_empty() {
                                            "手机通知".into()
                                        } else {
                                            format!("手机通知 · {app_name}")
                                        },
                                        body: brief,
                                        payload: String::new(),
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
                    _ => {}
                },
            }
        }
    }
}

/// 本地时间 HH:MM，接力记录的抬头用
fn hhmm() -> String {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    unsafe {
        let mut t: SYSTEMTIME = std::mem::zeroed();
        GetLocalTime(&mut t);
        format!("{:02}:{:02}", t.wHour, t.wMinute)
    }
}

/// 记一条接力历史（最新在最前）。全部记录都留着，并且落盘，重开还能看到
fn push_hist(sh: &Arc<Shared>, kind: u8, dir: u8, text: String, full: String, url: String) {
    let mut h = sh.hist.lock().unwrap();
    h.insert(
        0,
        Hist {
            t: hhmm(),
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
    if let Some(arr) = v.as_array() {
        for e in arr {
            let text = e.get("text").and_then(|x| x.as_str()).unwrap_or("").to_string();
            // 老记录没有 full 字段，退回摘要，至少复制按钮还能用
            let full = match e.get("full").and_then(|x| x.as_str()) {
                Some(f) if !f.is_empty() => f.to_string(),
                _ => text.clone(),
            };
            out.push(Hist {
                t: e.get("t").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                kind: e.get("kind").and_then(|x| x.as_u64()).unwrap_or(0) as u8,
                dir: e.get("dir").and_then(|x| x.as_u64()).unwrap_or(0) as u8,
                text,
                full,
                url: e.get("url").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            });
        }
    }
    out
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
    log(&format!(
        "[relay] 电脑剪贴板推给手机，{} 字，{} 片",
        text.chars().count(),
        total
    ));
    sh.relay_clip.store(true, Ordering::Relaxed);
    *sh.notice.lock().unwrap() = Some(("电脑复制的内容已同步到手机".into(), 1));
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
    // 免扫码直连拿到的会话，手机侧记的是 WLAN；扫码进来的记 SCAN
    let ctype = if sh.pair_mode.load(Ordering::Relaxed) { "WLAN" } else { "SCAN" };
    let body = serde_json::json!({
        "type": "startup",
        "data": {
            "version": 1,
            "pcInfo": {
                "ip": local_ip(remote),
                "pcDeviceId": short,
                "pcDeviceName": name,
                "key": id_hex(32),
                "iv": id_hex(16),
                "accountOpenId": open_id,
                "accountName": account,
                "connectType": ctype,
            },
            "appInfo": [
                // 官方在这条 startup 里报的是 PC 侧各服务的监听端口。
                // 我们只声明接力这一项，别的服务没有对外监听就不往上报。
                {"appName": "vivo_relay", "version": 1}
            ],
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

/// 本机所在网段的前三段，例如 192.168.1
fn lan_prefix() -> Option<String> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    // 不会真的发包，只是让系统选一条出口路由，从而拿到本机内网地址
    s.connect("223.5.5.5:80").ok()?;
    match s.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(v) => {
            let o = v.octets();
            Some(format!("{}.{}.{}", o[0], o[1], o[2]))
        }
        _ => None,
    }
}

/// 扫一遍本网段，找出开着 10191 的地址（手机换了 IP 时靠这个找回来）。
/// 探的是常开的叫醒端口，不是只在会话期间才开的 10380。
fn sweep_phone(skip: &str) -> Vec<String> {
    let Some(prefix) = lan_prefix() else { return Vec::new() };
    // 本机在这张网卡上的地址必须跳过：官方办公套件的常驻服务（vivoesService_x64）
    // 就监听在 10191，扫到它会当成手机去发一次免扫码握手，官方客户端那边
    // 就会弹出一个莫名其妙的连接请求。手机锁屏连不上时最容易走到这一步。
    let me = local_ip("223.5.5.5");
    let (tx, rx) = std::sync::mpsc::channel();
    for h in 1..255u32 {
        let ip = format!("{prefix}.{h}");
        if ip == skip || ip == "127.0.0.1" || (!me.is_empty() && ip == me) {
            continue;
        }
        let tx = tx.clone();
        std::thread::spawn(move || {
            if let Ok(addr) = format!("{ip}:{HANDSHAKE_PORT}").parse::<std::net::SocketAddr>() {
                if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(260)).is_ok() {
                    let _ = tx.send(ip);
                }
            }
        });
    }
    drop(tx);
    let mut out = Vec::new();
    while let Ok(ip) = rx.recv_timeout(Duration::from_millis(1200)) {
        out.push(ip);
    }
    out
}

/// 手机的“叫醒”端口：常开，只有 PC 主动连它、并当场拿到允许，手机才会把 10380 开起来。
const HANDSHAKE_PORT: u16 = 10191;
/// 帧头：10 字节魔数 + 4 字节大端长度 + JSON 正文
const HS_MAGIC: &[u8; 10] = b"PAY_LOAD_1";

/// 免扫码的第一步：向 10191 要一次连接许可，返回本次会话用的新 token。
///
/// 手机认可就回 `bytes:[1]`，随后 10380 自己打开；已经有别的设备连着时回 `bytes:[11]`。
/// token 是每次现造的 64 位十六进制，跟账号、跟扫码都没有关系。
fn handshake(sh: &Arc<Shared>, ip: &str) -> Result<String, String> {
    let (name, mac) = {
        let c = sh.cfg.lock().unwrap();
        (c.name.clone(), c.mac.clone())
    };
    let token = id_hex(64);
    let extra = format!("{{\"connectType\":1,\"token\":\"{token}\"}}");
    let body = serde_json::json!({
        "account": "",
        "bytes": [0],
        "channel": 0,
        "deviceName": name,
        "extra_info": extra,
        "id": 87654321,
        "open_Id": "",
        "service_id": "com.vivo.pcsuite.SERVICE",
        "target_id": mac.to_lowercase(),
        "type": 1,
    })
    .to_string();

    let mut frame = Vec::with_capacity(body.len() + 14);
    frame.extend_from_slice(HS_MAGIC);
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(body.as_bytes());

    let addr = resolve(ip, HANDSHAKE_PORT).map_err(|e| format!("地址解析失败: {e}"))?;
    let mut tcp = TcpStream::connect_timeout(&addr, Duration::from_millis(1500))
        .map_err(|e| format!("连不上手机 {ip}:{HANDSHAKE_PORT}（{e}）"))?;
    let _ = tcp.set_nodelay(true);
    // 手机上可能会弹一次确认，给足 12 秒；超时就当对方拒绝，不再无限等
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(12)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(3)));
    tcp.write_all(&frame).map_err(|e| format!("发送失败: {e}"))?;
    let _ = tcp.flush();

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
            if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut {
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

/// 挂断当前会话，停在未连接页：不自动出码、也不自动去敲手机，等用户选入口。
/// 电脑端点「断开」和手机侧主动断开都走这里，两边行为保持一致。
fn detach_idle(sh: &Arc<Shared>, msg: &str) {
    *sh.ip.lock().unwrap() = String::new();
    *sh.token.lock().unwrap() = String::new();
    // 连接没了，接力能力状态跟着清掉
    sh.relay_clip.store(false, Ordering::Relaxed);
    sh.relay_brower.store(false, Ordering::Relaxed);
    sh.feat_clip.store(false, Ordering::Relaxed);
    sh.feat_brower.store(false, Ordering::Relaxed);
    sh.set_state(1, msg);
    // 断开也是连接状态的一种，同样更新状态栏（中性灰）
    *sh.notice.lock().unwrap() = Some((msg.to_string(), 0));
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
                *sh.notice.lock().unwrap() = Some((String::new(), 0));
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
                        // 手机明确拒绝：再扫网段、再试都没意义，直接把结果告诉用户
                        if let Some(why) = e.strip_prefix("拒绝|") {
                            *sh.ip.lock().unwrap() = String::new();
                            sh.resume_q.lock().unwrap().clear();
                            sh.swept.store(false, Ordering::Relaxed);
                            sh.set_state(3, why);
                            // 结果只走状态栏左侧那条提示，不往页面里写
                            *sh.notice.lock().unwrap() = Some((why.to_string(), 2));
                            std::thread::sleep(Duration::from_millis(300));
                            continue;
                        }
                        // 手机可能换了 IP（DHCP 重分配/从别处回家）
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
                        // 再扫一遍本网段，找开着 10191 的手机
                        let mut next = None;
                        if !sh.swept.swap(true, Ordering::Relaxed) {
                            let hosts = sweep_phone(&ip);
                            log(&format!("[hs] 局域网扫到 {} 台开着 10191 的设备", hosts.len()));
                            sh.resume_q.lock().unwrap().extend(hosts);
                        }
                        {
                            let mut q = sh.resume_q.lock().unwrap();
                            if !q.is_empty() {
                                next = Some(q.remove(0));
                            }
                        }
                        if let Some(nip) = next {
                            log(&format!("[hs] 换个地址再试: {nip}"));
                            *sh.ip.lock().unwrap() = nip;
                            sh.set_state(1, "正在找上次的手机…");
                            continue;
                        }
                        let name = sh.display_name();
                        *sh.ip.lock().unwrap() = String::new();
                        sh.set_state(1, &format!("连不上 {name}：{e}"));
                        std::thread::sleep(Duration::from_millis(300));
                        continue;
                    }
                }
            }
            log(&format!("[ws] 尝试连接 {ip}"));
            match ws_connect(&ip, &token) {
                Ok(io) => {
                    log("[ws] 握手成功，开始保活");
                    sh.set_state(2, "已连接");
                    sh.remember(&ip);
                    *sh.notice.lock().unwrap() =
                        Some((format!("已连接 {}", sh.display_name()), 1));
                    sh.resume_q.lock().unwrap().clear();
                    // 告诉手机本机名字，手机界面上的电脑名就取这里
                    if let Ok(mut q) = sh.outbox.lock() {
                        // 先声明能力，再报身份，官方的顺序也是这样
                        q.push(pc_config(&sh));
                        q.push(shadow_like(&sh, &ip));
                        q.push(shadow_ready());
                        // 我们没有官方的 vivorelay（8904 那条接力通道），所以这里如实说 0：
                        // 报 1 的话手机以为接力通道已连上，剪贴板就不走 ws 了，两边都收不到
                        q.push("RELAY_CONNECT_STATUS:0".to_string());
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
                    // 手机侧断开：同样停在未连接页等用户决定
                    let name = sh.display_name();
                    log(&format!("[ws] {name} 断开了连接，停在未连接页"));
                    detach_idle(&sh, &format!("{name} 断开了连接"));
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
                    // 手机换了 IP 时，扫一遍本网段找开着 10191 的设备，换地址再试一次
                    let mut next = None;
                    if !sh.swept.swap(true, Ordering::Relaxed) {
                        let hosts = sweep_phone(&ip);
                        log(&format!("[ws] 局域网扫到 {} 台开着 10191 的设备", hosts.len()));
                        sh.resume_q.lock().unwrap().extend(hosts);
                    }
                    {
                        let mut q = sh.resume_q.lock().unwrap();
                        if !q.is_empty() {
                            next = Some(q.remove(0));
                        }
                    }
                    if let Some(nip) = next {
                        log(&format!("[ws] 换个地址再试: {nip}"));
                        *sh.ip.lock().unwrap() = nip;
                        sh.set_state(1, "正在找上次的手机…");
                        continue;
                    }
                    // 还是不行就停下，等用户再点一次，不要自己反复去敲手机
                    let name = sh.display_name();
                    *sh.ip.lock().unwrap() = String::new();
                    sh.set_state(1, &format!("连不上 {name}：{e}"));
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
    /// 上次连上的手机：地址和设备名。会话 token 不落盘——每次连接现取
    pub last_ip: String,
    pub last_name: String,
    /// 界面基准字号（号）：12 是标准，界面上其他文字都按 font/12 等比缩放
    pub font: f32,
}

/// 界面基准字号的标准值，1.0 倍就是它
pub const FONT_BASE: f32 = 12.0;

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
            last_ip: String::new(),
            last_name: String::new(),
            font: FONT_BASE,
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
        if let Some(t) = relay_text(&fname, data) {
            // 只认手机那边「文本分享」产生的这个文件名，免得用户真传的 txt 文档被塞进剪贴板
            if fname.contains("文本分享") {
                handle_share_text(sh, &t);
            }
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
        *sh.notice.lock().unwrap() = Some(("手机分享的文字已放进电脑剪贴板".into(), 1));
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
        *sh2.notice.lock().unwrap() = Some((text, if ok { 1 } else { 2 }));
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

