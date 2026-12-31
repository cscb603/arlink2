//! ARLink 南京离线信箱客户端（v2.5，store-and-forward）。
//!
//! 默认关闭；开启后由用户输一次密码，本地只存 `sha256(password + salt)`，
//! 不落明文、不随发布包分发。所有大文件走恒定内存的 HTTP/1.1 流式读写，
//! 绝不把 500MB 整文件读进内存。

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

const BOX_CONFIG_FILE: &str = "cloud_box.json";
const BOX_SALT: &str = "xtap-arlink-box-2026";
const DEFAULT_SERVER: &str = "http://119.45.165.99/arlink-box";
pub const MAX_DEPOSIT_BYTES: u64 = 500 * 1024 * 1024;
const CHUNK: usize = 64 * 1024;

fn default_server() -> String {
    DEFAULT_SERVER.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoxConfig {
    #[serde(default)]
    pub enabled: bool,
    /// 密码哈希（sha256(password + BOX_SALT)），本地不存明文。
    #[serde(default)]
    pub key_sha: String,
    #[serde(default = "default_server")]
    pub server: String,
}

impl Default for BoxConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            key_sha: String::new(),
            server: default_server(),
        }
    }
}

impl BoxConfig {
    pub fn configured(&self) -> bool {
        self.key_sha.len() == 64
    }
}

pub fn key_hash(password: &str) -> String {
    let mut h = Sha256::new();
    h.update(password.as_bytes());
    h.update(BOX_SALT.as_bytes());
    format!("{:x}", h.finalize())
}

pub fn load_config(root: &Path) -> BoxConfig {
    match std::fs::read_to_string(root.join(BOX_CONFIG_FILE)) {
        Ok(s) => serde_json::from_str(&s).unwrap_or_default(),
        Err(_) => BoxConfig::default(),
    }
}

pub fn save_config(root: &Path, cfg: &BoxConfig) -> Result<()> {
    let s = serde_json::to_string_pretty(cfg)?;
    std::fs::write(root.join(BOX_CONFIG_FILE), s)?;
    Ok(())
}

// ── URL / 百分号编解码 ────────────────────────────────────────────────

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(hex) = std::str::from_utf8(&b[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn host_port_path(url: &str) -> Result<(String, u16, String)> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("离线信箱仅支持 http:// 地址"))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>()?),
        None => (authority.to_string(), 80),
    };
    if host.is_empty() {
        bail!("离线信箱地址缺少主机名");
    }
    Ok((host, port, path.to_string()))
}

type HttpResponse = (u16, Vec<(String, String)>, Vec<u8>);

enum BodySource<'a> {
    Empty,
    Bytes(&'a [u8]),
    Reader(&'a mut dyn Read, u64),
}

/// 极简 HTTP/1.1 客户端：大文件恒定内存，响应体可直写 sink。
fn http_exchange(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: BodySource<'_>,
    sink: Option<&mut dyn Write>,
) -> Result<HttpResponse> {
    let (host, port, path) = host_port_path(url)?;
    let mut stream = TcpStream::connect((host.as_str(), port))
        .with_context(|| format!("连接离线信箱 {host}:{port} 失败"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1800)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1800)));

    let cl = match &body {
        BodySource::Empty => 0u64,
        BodySource::Bytes(b) => b.len() as u64,
        BodySource::Reader(_, n) => *n,
    };
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nContent-Length: {cl}\r\nConnection: close\r\n"
    )?;
    for (k, v) in headers {
        write!(stream, "{k}: {v}\r\n")?;
    }
    stream.write_all(b"\r\n")?;
    match body {
        BodySource::Empty => {}
        BodySource::Bytes(b) => stream.write_all(b)?,
        BodySource::Reader(r, _) => {
            let mut buf = vec![0u8; CHUNK];
            loop {
                let n = r.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                stream.write_all(&buf[..n])?;
            }
        }
    }
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut status = String::new();
    reader.read_line(&mut status)?;
    let code: u16 = status
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow!("离线信箱响应异常: {status}"))?
        .parse()?;
    let mut resp_headers = Vec::new();
    let mut content_length: Option<u64> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let v = v.trim().to_string();
            if kl == "content-length" {
                content_length = v.parse().ok();
            }
            resp_headers.push((kl, v));
        }
    }
    let mut resp_body = Vec::new();
    if let Some(sink) = sink {
        if code == 200 {
            if let Some(n) = content_length {
                std::io::copy(&mut reader.take(n), sink)?;
            } else {
                std::io::copy(&mut reader, sink)?;
            }
        }
    } else if let Some(n) = content_length {
        resp_body.resize(n as usize, 0);
        reader.read_exact(&mut resp_body)?;
    } else {
        reader.read_to_end(&mut resp_body)?;
    }
    Ok((code, resp_headers, resp_body))
}

fn header<'a>(headers: &'a [(String, String)], key: &str) -> &'a str {
    headers
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .unwrap_or("")
}

fn check_json(code: u16, body: &[u8]) -> Result<Value> {
    let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({"error": "响应非 JSON"}));
    if !(200..300).contains(&code) {
        bail!(
            "{}",
            v.get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("请求失败")
        );
    }
    Ok(v)
}

// ── 对外 API ──────────────────────────────────────────────────────────

/// 查询投递给本机的待取件列表。
pub fn tickets(cfg: &BoxConfig, device: &str) -> Result<Vec<Value>> {
    let url = format!(
        "{}/tickets?device={}",
        cfg.server.trim_end_matches('/'),
        pct_encode(device)
    );
    let (code, _, body) = http_exchange("GET", &url, &[], BodySource::Empty, None)?;
    let v = check_json(code, &body)?;
    Ok(v.get("tickets")
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_default())
}

/// 把本地文件流式投递到服务器（≤500MB）。
pub fn deposit(cfg: &BoxConfig, from: &str, to: &str, name: &str, path: &Path) -> Result<Value> {
    if !cfg.enabled || !cfg.configured() {
        bail!("离线信箱未开启或未设置密码");
    }
    let size = std::fs::metadata(path)?.len();
    if size == 0 {
        bail!("空文件不能投递");
    }
    if size > MAX_DEPOSIT_BYTES {
        bail!("超过 500MB 单件上限，请改走设备直连");
    }
    let url = format!(
        "{}/deposit?to={}&name={}",
        cfg.server.trim_end_matches('/'),
        pct_encode(to),
        pct_encode(name)
    );
    let mut f = std::fs::File::open(path)?;
    let hdrs = [
        ("X-XTAP-Key", cfg.key_sha.as_str()),
        ("X-ARLink-From", from),
        ("Content-Type", "application/octet-stream"),
    ];
    let (code, _, body) =
        http_exchange("POST", &url, &hdrs, BodySource::Reader(&mut f, size), None)?;
    check_json(code, &body)
}

/// 流式下载取件到 `inbox_dir`，返回落盘文件名；服务端下载成功后立即删除。
pub fn download(
    cfg: &BoxConfig,
    ticket_id: &str,
    device: &str,
    inbox_dir: &Path,
) -> Result<String> {
    if !ticket_id.chars().all(|c| c.is_ascii_hexdigit()) || ticket_id.len() != 16 {
        bail!("取件 ID 非法");
    }
    std::fs::create_dir_all(inbox_dir)?;
    let url = format!(
        "{}/download/{ticket_id}?device={}",
        cfg.server.trim_end_matches('/'),
        pct_encode(device)
    );
    // 先拿文件名与大小，再流式落盘（唯一临时文件 → rename，避免半成品或并发写冲突）
    let tmp = inbox_dir.join(format!(".box_{ticket_id}_{}.tmp", std::process::id()));
    let (code, headers, _) = {
        let mut f = std::fs::File::create(&tmp)?;
        match http_exchange("GET", &url, &[], BodySource::Empty, Some(&mut f)) {
            Ok(v) => v,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        }
    };
    if code != 200 {
        let _ = std::fs::remove_file(&tmp);
        bail!("下载失败（HTTP {code}）");
    }
    let name = pct_decode(header(&headers, "x-arlink-name"));
    let safe_name: String = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let safe_name = if safe_name.trim().is_empty() {
        format!("box_{ticket_id}.bin")
    } else {
        safe_name
    };
    let dst = unique_path(inbox_dir, &safe_name);
    std::fs::rename(&tmp, &dst)?;
    Ok(dst
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned())
}

fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    if !p.exists() {
        return p;
    }
    let stem = Path::new(name)
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy();
    let ext = Path::new(name)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    for i in 1..1000 {
        let cand = dir.join(format!("{stem}_{i}{ext}"));
        if !cand.exists() {
            return cand;
        }
    }
    dir.join(format!("box_{}.bin", uuid::Uuid::new_v4()))
}

/// 忽略并删除服务器上的待取件。
pub fn delete_ticket(cfg: &BoxConfig, ticket_id: &str, device: &str) -> Result<()> {
    if !ticket_id.chars().all(|c| c.is_ascii_hexdigit()) || ticket_id.len() != 16 {
        bail!("取件 ID 非法");
    }
    let url = format!(
        "{}/ticket/{ticket_id}?device={}",
        cfg.server.trim_end_matches('/'),
        pct_encode(device)
    );
    let (code, _, body) = http_exchange("DELETE", &url, &[], BodySource::Empty, None)?;
    check_json(code, &body)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_hash_matches_server_salt() {
        // 与服务端 sha256("960872" + "xtap-arlink-box-2026") 对齐
        let mut h = Sha256::new();
        h.update(b"960872xtap-arlink-box-2026");
        assert_eq!(key_hash("960872"), format!("{:x}", h.finalize()));
    }

    #[test]
    fn pct_roundtrip_chinese() {
        let s = "测试 文件 #1.bin";
        assert_eq!(pct_decode(&pct_encode(s)), s);
    }

    #[test]
    fn host_port_default_80() {
        let (h, p, path) =
            host_port_path("http://119.45.165.99/arlink-box/tickets?device=A").unwrap();
        assert_eq!(h, "119.45.165.99");
        assert_eq!(p, 80);
        assert_eq!(path, "/arlink-box/tickets?device=A");
    }
}
