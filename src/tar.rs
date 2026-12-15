//! 极简 ustar：手机端就是把 tar 解到目标目录，所以只需要最朴素的格式。

pub struct Entry {
    pub name: String,
    pub data: Vec<u8>,
}

fn read_octal(b: &[u8]) -> u64 {
    let mut v = 0u64;
    for &c in b {
        if c >= b'0' && c <= b'7' {
            v = v * 8 + (c - b'0') as u64;
        } else if c == 0 || c == b' ' {
            continue;
        } else {
            break;
        }
    }
    v
}

/// 解析手机回传的 tar，返回 (文件名, 内容)
pub fn parse(buf: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + 512 <= buf.len() {
        let h = &buf[off..off + 512];
        if h.iter().all(|&b| b == 0) {
            break;
        }
        let name_end = h[..100].iter().position(|&b| b == 0).unwrap_or(100);
        let mut name = String::from_utf8_lossy(&h[..name_end]).to_string();
        let prefix_end = h[345..500].iter().position(|&b| b == 0).unwrap_or(155);
        if prefix_end > 0 {
            let prefix = String::from_utf8_lossy(&h[345..345 + prefix_end]).to_string();
            name = format!("{prefix}/{name}");
        }
        let size = read_octal(&h[124..136]) as usize;
        let typeflag = h[156];
        off += 512;
        if off + size > buf.len() {
            if size > 0 {
                out.push((name, buf[off.min(buf.len())..].to_vec()));
            }
            break;
        }
        let data = buf[off..off + size].to_vec();
        off += size;
        off += (512 - size % 512) % 512;
        // 0/'\0' 是普通文件，'x'/'g' 是 pax 扩展头，跳过
        if typeflag == b'x' || typeflag == b'g' {
            continue;
        }
        if typeflag == b'5' || name.ends_with('/') {
            continue;
        }
        if !name.is_empty() {
            out.push((name, data));
        }
    }
    out
}

fn octal(dst: &mut [u8], value: u64) {
    let s = format!("{:0width$o}", value, width = dst.len() - 1);
    let bytes = s.as_bytes();
    let n = bytes.len().min(dst.len() - 1);
    dst[..n].copy_from_slice(&bytes[..n]);
    for b in dst.iter_mut().skip(n) {
        *b = 0;
    }
}

fn write_header(out: &mut Vec<u8>, name: &str, size: u64, is_dir: bool) {
    let mut h = [0u8; 512];

    // 名字超过 100 字节时，尽量用 prefix 拆开
    let (prefix, base) = if name.len() <= 100 {
        ("", name)
    } else {
        match name.rfind('/') {
            Some(pos) if pos <= 155 && name.len() - pos - 1 <= 100 => (&name[..pos], &name[pos + 1..]),
            _ => ("", &name[..100]),
        }
    };

    let b = base.as_bytes();
    h[..b.len().min(100)].copy_from_slice(&b[..b.len().min(100)]);
    octal(&mut h[100..108], if is_dir { 0o755 } else { 0o644 });
    octal(&mut h[108..116], 0);
    octal(&mut h[116..124], 0);
    octal(&mut h[124..136], size);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    octal(&mut h[136..148], now);
    for b in h[148..156].iter_mut() {
        *b = b' ';
    }
    h[156] = if is_dir { b'5' } else { b'0' };
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[265..269].copy_from_slice(b"vdrp");
    h[297..301].copy_from_slice(b"vdrp");
    if !prefix.is_empty() {
        let p = prefix.as_bytes();
        h[345..345 + p.len().min(155)].copy_from_slice(&p[..p.len().min(155)]);
    }

    let sum: u32 = h.iter().map(|b| *b as u32).sum();
    let chk = format!("{:06o}\0 ", sum);
    h[148..156].copy_from_slice(chk.as_bytes());

    out.extend_from_slice(&h);
}

pub fn build(entries: &[Entry]) -> Vec<u8> {
    let mut out = Vec::new();
    for e in entries {
        write_header(&mut out, &e.name, e.data.len() as u64, false);
        out.extend_from_slice(&e.data);
        let pad = (512 - (e.data.len() % 512)) % 512;
        out.extend(std::iter::repeat(0u8).take(pad));
    }
    out.extend(std::iter::repeat(0u8).take(1024));
    out
}