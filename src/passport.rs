//! vivo 账号扫码登录。
//!
//! 协议取自 passport 前端（client_id 131 / pcLogin 场景）：
//! 请求参数以「16 位随机 hex 作 AES-128-CBC 密钥 + 固定 IV」加密成 encData，
//! 该密钥再用内置 RSA 公钥做 PKCS#1 v1.5 加密成 encKey，一并 form 提交。
//! 响应体同样以该密钥加密，形如 `enc:<hex>`。

use cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use md5::{Digest, Md5};
use rsa::pkcs8::DecodePublicKey;
use rsa::rand_core::{OsRng, RngCore};
use rsa::{Pkcs1v15Encrypt, RsaPublicKey};

use crate::engine::winhttp_post;

const HOST: &str = "passport.vivo.com.cn";
const REFERER: &str = "https://passport.vivo.com.cn/";
const IV: &[u8; 16] = b"16-Bytes--String";
const UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// 官方前端里 `enckey` 用的那把公钥（DER 的 base64，不含 PEM 头尾）
const PUB_B64: &str = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAgF21fulwAZs3l6ru8M2fLPDO9Y4+0zOF0Dblz7nOmrGYGDIpcPwegNYLvpQrcFq2YjfCzVF+n1xd+k8hiYxdwggp9oiB9UCN4MLr+qOZXtWKxBJDQAOn3w+tu0SwGwKsONI+CDGtF5l5yfjAunTYwLduc3aqZjPmo2UXbGdGqrGbxPS5lY3/kZykce+i+txO7vYfJevHYyg5eaOGfpjN8/666L60mv+Xpqd272c3VcbjbYW5ZJCljhZnHR+cPeAyn6P5encb0afQhoyz0LnARiRP51C9Nv4avG/RbGgD2o4asbaEXJ6zPgDxRE4e34EkhGM46XcmmJeQSA54LSJ43QIDAQAB";

/// 扫码流程阶段。
pub enum Step {
    /// 还没扫（15015）或刚扫上、手机上还没点确认（15021）
    Wait,
    /// 已扫上，手机待确认
    Scanned { nick: String, avatar: String },
    /// 手机已确认，凭证到手
    Done(Login),
    /// 二维码失效等
    Expired,
}

pub struct Login {
    pub nick: String,
    pub openid: String,
    pub avatar: String,
    pub token: String,
}

// ---------------- 编码工具 ----------------

fn to_hex(b: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(b.len() * 2);
    for &x in b {
        s.push(H[(x >> 4) as usize] as char);
        s.push(H[(x & 15) as usize] as char);
    }
    s
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    if b.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(b.len() / 2);
    let mut i = 0;
    while i < b.len() {
        let hi = (b[i] as char).to_digit(16)?;
        let lo = (b[i + 1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
        i += 2;
    }
    Some(out)
}

/// 等价于 JS 的 encodeURIComponent
fn enc_uri(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')');
        if keep {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{:02X}", b));
        }
    }
    out
}

fn ser(kv: &[(String, String)]) -> String {
    kv.iter()
        .map(|(k, v)| format!("{k}={}", enc_uri(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn md5_hex(s: &str) -> String {
    let mut h = Md5::new();
    h.update(s.as_bytes());
    to_hex(&h.finalize())
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

// ---------------- 加密 ----------------

fn new_aes_key() -> String {
    let mut b = [0u8; 8];
    OsRng.fill_bytes(&mut b);
    to_hex(&b) // 16 个 hex 字符，正好 16 字节
}

fn aes_encrypt_hex(key: &str, plain: &str) -> Result<String, String> {
    let enc = cbc::Encryptor::<aes::Aes128>::new_from_slices(key.as_bytes(), IV)
        .map_err(|e| e.to_string())?;
    let ct = enc.encrypt_padded_vec_mut::<Pkcs7>(plain.as_bytes());
    Ok(to_hex(&ct))
}

fn aes_decrypt_hex(key: &str, hex: &str) -> Option<String> {
    let raw = from_hex(hex)?;
    let dec = cbc::Decryptor::<aes::Aes128>::new_from_slices(key.as_bytes(), IV).ok()?;
    let pt = dec.decrypt_padded_vec_mut::<Pkcs7>(&raw).ok()?;
    String::from_utf8(pt).ok()
}

fn rsa_wrap(key: &str) -> Result<String, String> {
    use base64::Engine;
    // 走 DER 而不是 PEM：rsa 用的 pem-rfc7468 要求每行不超 64 字符，
    // 官方这把公钥的 base64 是一整行 392 字符，按 PEM 解析必然报 invalid Base64
    let der = base64::engine::general_purpose::STANDARD
        .decode(PUB_B64)
        .map_err(|e| format!("公钥 Base64 解析失败: {e}"))?;
    let pub_key =
        RsaPublicKey::from_public_key_der(&der).map_err(|e| format!("公钥解析失败: {e}"))?;
    let ct = pub_key
        .encrypt(&mut OsRng, Pkcs1v15Encrypt, key.as_bytes())
        .map_err(|e| format!("RSA 加密失败: {e}"))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(&ct))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 出问题的就是这个函数：公钥解析 + RSA 加密，全程离线，不碰网络
    #[test]
    fn rsa_wrap_roundtrip() {
        let s = rsa_wrap("0123456789abcdef").expect("RSA 加密失败");
        // 2048 位密钥，密文 256 字节，base64 后 344 字符
        assert_eq!(s.len(), 344, "密文长度不对: {}", s.len());
        // 同一明文每次加密结果不同（PKCS#1 v1.5 随机填充），长度必须一致
        let t = rsa_wrap("0123456789abcdef").expect("RSA 加密失败");
        assert_eq!(t.len(), 344);
        assert_ne!(s, t);
    }

    /// 真打一次官方接口，验证 WinHTTP + AES 加密参数 + 响应解密这整条链。
    /// 标 ignore：平时不跑，需要时手动跑一次，绝不轮询
    #[test]
    #[ignore]
    fn qr_once() {
        let scan = generate_qr().expect("申请二维码失败");
        assert!(
            scan.starts_with("VIVO_ACCOUNT:"),
            "二维码内容不像登录码: {scan}"
        );
        println!("scanCodeNum = {scan}");
    }
}

/// 组装请求体，返回 (form body, 本次使用的 AES 密钥)
fn build_body(params: &[(&str, String)]) -> Result<(String, String), String> {
    let key = new_aes_key();
    let ts = now_ms();
    let nounce = md5_hex(&format!("{}{}", ts, OsRng.next_u32() % 1000));

    let mut kv: Vec<(String, String)> =
        params.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
    for (k, v) in [
        ("countryCode", "CN".to_string()),
        ("deviceType", "pc".to_string()),
        ("timeStamp", ts.to_string()),
        ("nounce", nounce),
        ("locale", "zh_CN".to_string()),
        ("authcookie", "1".to_string()),
        ("e", "3".to_string()),
        ("msminv", "26060500".to_string()),
    ] {
        kv.push((k.to_string(), v));
    }

    let enc_data = aes_encrypt_hex(&key, &ser(&kv))?;
    let enc_key = rsa_wrap(&key)?;
    let body = format!(
        "encData={}&encKey={}&encVer=1_1_2",
        enc_uri(&enc_data),
        enc_uri(&enc_key)
    );
    Ok((body, key))
}

// ---------------- 接口 ----------------

fn call(path: &str, params: &[(&str, String)]) -> Result<(i64, serde_json::Value), String> {
    let (body, key) = build_body(params)?;
    let headers = vec![
        ("User-Agent".to_string(), UA.to_string()),
        ("Referer".to_string(), REFERER.to_string()),
        ("Origin".to_string(), "https://passport.vivo.com.cn".to_string()),
        ("X-Requested-With".to_string(), "XMLHttpRequest".to_string()),
        ("Accept".to_string(), "application/json, text/plain, */*".to_string()),
        (
            "Content-Type".to_string(),
            "application/x-www-form-urlencoded;charset=UTF-8;".to_string(),
        ),
    ];
    let resp = winhttp_post(HOST, path, &headers, body.as_bytes())?;
    let text = String::from_utf8_lossy(&resp.body).to_string();

    let hex = text.trim().trim_start_matches("enc:");
    let plain = if text.trim().starts_with("enc:") {
        aes_decrypt_hex(&key, hex).unwrap_or_else(|| text.clone())
    } else {
        text.clone()
    };

    let v: serde_json::Value =
        serde_json::from_str(plain.trim()).map_err(|e| format!("响应解析失败: {e} / {}", trunc(&plain)))?;
    let code = v.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
    plog(&format!(
        "[pass] {} code={} {}",
        path.rsplit('/').next().unwrap_or(path),
        code,
        trunc(&mask(&plain))
    ));
    Ok((code, v))
}

fn trunc(s: &str) -> String {
    s.chars().take(160).collect()
}

/// 写一行诊断日志到工作目录的 Vdrop.log（与主程序的日志同一个文件）
fn plog(s: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("Vdrop.log")
    {
        let _ = writeln!(f, "{s}");
    }
}

/// 日志里不留真 token
fn mask(s: &str) -> String {
    let key = "\"vivoToken\":\"";
    let mut out = String::from(s);
    let mut from = 0usize;
    while let Some(rel) = out[from..].find(key) {
        let i = from + rel;
        let start = i + key.len();
        match out[start..].find('"') {
            Some(j) => {
                out.replace_range(start..start + j, "***");
                from = start + 3;
            }
            None => break,
        }
    }
    out
}

fn s_at(v: &serde_json::Value, path: &str) -> String {
    v.pointer(path)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

/// 申请二维码，返回二维码内容（`VIVO_ACCOUNT:` 开头的串）
pub fn generate_qr() -> Result<String, String> {
    let (code, v) = call(
        "/pass/QRCode/login/generateQRCode",
        &[("QRCodeScene", "pcLogin".to_string())],
    )?;
    if code != 0 {
        return Err(format!(
            "申请二维码失败: code={code} {}",
            s_at(&v, "/msg")
        ));
    }
    let sc = s_at(&v, "/data/scanCodeNum");
    if sc.is_empty() {
        return Err("二维码内容为空".into());
    }
    Ok(sc)
}

/// 轮询一次。已扫码但未确认时返回 Scanned，确认后返回 Done。
pub fn step(scan: &str) -> Result<Step, String> {
    let arg = vec![("scanCodeNum", scan.to_string())];
    let (code, v) = call("/pass/QRCode/login/checkQRCodeState", &arg)?;

    if code == 15015 {
        return Ok(Step::Wait);
    }
    if code == 15016 || code == 15018 {
        // 二维码失效 / 不支持的码
        return Ok(Step::Expired);
    }
    if code != 0 {
        return Ok(Step::Wait);
    }

    let nick = s_at(&v, "/data/nickName");
    let avatar = s_at(&v, "/data/avatar");
    let openid = s_at(&v, "/data/openid");

    let (c2, v2) = call("/pass/QRCode/login/checkUserConfirm", &arg)?;
    if c2 == 0 {
        let token = s_at(&v2, "/data/vivoToken");
        let oid = {
            let t = s_at(&v2, "/data/openid");
            if t.is_empty() { openid } else { t }
        };
        if token.is_empty() {
            return Err("已确认但未返回 token".into());
        }
        return Ok(Step::Done(Login {
            nick,
            openid: oid,
            avatar,
            token,
        }));
    }

    Ok(Step::Scanned { nick, avatar })
}
