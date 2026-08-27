//! 通信协议：长度前缀帧（§2.5）。
//!
//! 帧结构（两端为同一份 Rust 代码，编码自洽）：
//! ```text
//! [u32 BE frame_len][u32 BE json_len][json 信封][payload 二进制]
//! frame_len = 4(json_len 字段) + json_len + payload_len
//! ```
//! Phase 3 在此追加 zstd 压缩/解压封装。

use crate::error::Result;
use anyhow::{anyhow, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 固定分片大小 4MB。
pub const CHUNK_SIZE: usize = 4 * 1024 * 1024;

/// 单帧最大字节数（防 OOM 兜底）：分片 4MB + 信封与压缩冗余余量。
pub const MAX_FRAME: usize = 80 * 1024 * 1024;

/// 文件夹传输归档后缀（v2.1 P0）：发送端把目录 tar 成 `<夹名>.arlinkdir.tar`，
/// 接收端识别此后缀自动解包为文件夹。双端必须一致，属协议约定。
pub const DIR_TAR_SUFFIX: &str = ".arlinkdir.tar";

/// 帧类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MsgType {
    /// 文件分片。
    File,
    /// 文本消息。
    Message,
    /// 环境快照。
    Snapshot,
    /// 确认收到（分片/文件）。
    Ack,
    /// 校验失败请求重传。
    Nack,
    /// 去重探询（发送端问对端是否已有）。
    Probe,
    /// 对端回复：已有该内容。
    Have,
    /// 对端回复：需要该内容。
    Need,
    /// 续传探询：告知对端已接收分片偏移。
    ProbeResume,
    /// 测速探针（回环 RTT / 吞吐）。
    SpeedProbe,
    /// 测速探针回显。
    SpeedEcho,
    /// 心跳。
    Ping,
    /// Token 握手。
    Hello,
    /// AI 双向双工通道帧（Phase 7，ALPN `arlink-ai`）：JSON 载荷放 `extra`。
    Ai,
    /// v2.2: 并行流完成信号——某条文件传输流已写完全部分片。
    StreamDone,
    /// v2.2: 群聊广播消息——同 Token 圈内所有在线对端同时收到。
    GroupMessage,
}

/// 流量管道级别（§2.1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipeLevel {
    /// 0 级：高优控制管道。
    Control = 0,
    /// 1 级：发送文件管道。
    Send = 1,
    /// 2 级：接收文件管道。
    Recv = 2,
}

impl PipeLevel {
    /// 由 u8 解析。
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => PipeLevel::Send,
            2 => PipeLevel::Recv,
            _ => PipeLevel::Control,
        }
    }
}

/// 帧 JSON 信封（§2.5）。
///
/// 未使用字段默认省略以减小体积。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope {
    /// 消息唯一 ID（uuid v4），文件传输同一 msg_id 复用。
    pub msg_id: String,
    /// 帧类型。
    #[serde(rename = "type")]
    pub kind: MsgType,
    /// 管道优先级 0/1/2。
    pub pipe_level: u8,
    /// 来源设备标识。
    pub from: String,
    /// 目标设备标识。
    pub to: String,

    /// 清洗后文件名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    /// 原始未清洗文件名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_filename: Option<String>,
    /// 文件总字节数。
    #[serde(default)]
    pub size: u64,
    /// 当前分片索引。
    #[serde(default)]
    pub chunk_idx: u32,
    /// 总分片数。
    #[serde(default)]
    pub total_chunks: u32,
    /// 续传偏移（已接收字节数）。
    #[serde(default)]
    pub resume_offset: u64,
    /// MIME 类型。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    /// 文件完整 BLAKE3 哈希（hex）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blake3: Option<String>,
    /// 本帧 payload 是否经 zstd 压缩。
    #[serde(default)]
    pub compress: bool,
    /// 续传缺失分片列表（Need 帧，§2.6）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing: Option<Vec<u32>>,
    /// 发送端 Token 的 BLAKE3 摘要（hex）。
    pub token_hash: String,
    /// 业务优先级（保留字段）。
    #[serde(default)]
    pub priority: u8,
    /// Unix 时间戳（秒）。
    #[serde(default)]
    pub timestamp: i64,

    /// 文本消息内容 / 控制文本。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// 附加结构化数据（快照 / 探询列表等）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<serde_json::Value>,
    /// 发送端 iroh NodeId（hex，v2.0 起）：Hello/Ack 握手时交换，
    /// 供跨子网手动连接的一端回填对端 NodeId，后续经 iroh 寻址（§2.2#5）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    /// 图片消息缩略图（v2.2 P0-1「对话框发图」）：发送端生成的
    /// ≤360px / ≤40KB WebP `data:image/webp;base64,…` 预览，随聊天 JSON 走；
    /// 原图始终经 BLAKE3 文件管道（/api/upload）字节一致传输，绝不整图塞进聊天 JSON。
    /// 复用 MsgType::Message，不新增帧类型；`msg_id` 与所关联原图文件一致，
    /// 接收端点击缩略图即按该 msg_id 懒加载原图（GET /api/inbox/file/:msg_id）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
}

impl Envelope {
    /// 构造一个控制类帧（无文件字段）。
    pub fn control(kind: MsgType, from: &str, to: &str, token_hash: &str) -> Self {
        Envelope {
            msg_id: uuid::Uuid::new_v4().to_string(),
            kind,
            pipe_level: PipeLevel::Control as u8,
            from: from.to_string(),
            to: to.to_string(),
            filename: None,
            raw_filename: None,
            size: 0,
            chunk_idx: 0,
            total_chunks: 0,
            resume_offset: 0,
            mime: None,
            blake3: None,
            compress: false,
            missing: None,
            token_hash: token_hash.to_string(),
            priority: 0,
            timestamp: chrono::Utc::now().timestamp(),
            text: None,
            extra: None,
            node_id: None,
            thumb: None,
        }
    }
}

/// 写入一帧到异步流。
pub async fn write_frame<W>(w: &mut W, env: &Envelope, payload: &[u8]) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let json = serde_json::to_vec(env)?;
    let json_len = json.len();
    let frame_len = 4 + json_len + payload.len();
    if frame_len > MAX_FRAME {
        bail!("帧过大: {frame_len} 字节，超过上限 {MAX_FRAME}");
    }
    w.write_all(&(frame_len as u32).to_be_bytes()).await?;
    w.write_all(&(json_len as u32).to_be_bytes()).await?;
    w.write_all(&json).await?;
    if !payload.is_empty() {
        w.write_all(payload).await?;
    }
    w.flush().await?;
    Ok(())
}

/// 从异步流读取一帧。
pub async fn read_frame<R>(r: &mut R) -> Result<(Envelope, Vec<u8>)>
where
    R: AsyncRead + Unpin,
{
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf).await?;
    let frame_len = u32::from_be_bytes(len_buf) as usize;
    if !(4..=MAX_FRAME).contains(&frame_len) {
        bail!("非法帧长度: {frame_len}");
    }
    let mut jl_buf = [0u8; 4];
    r.read_exact(&mut jl_buf).await?;
    let json_len = u32::from_be_bytes(jl_buf) as usize;
    if json_len + 4 > frame_len {
        bail!("json_len 越界: json={json_len} frame={frame_len}");
    }
    let mut json = vec![0u8; json_len];
    r.read_exact(&mut json).await?;
    let payload_len = frame_len - 4 - json_len;
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        r.read_exact(&mut payload).await?;
    }
    let env: Envelope =
        serde_json::from_slice(&json).map_err(|e| anyhow!("信封反序列化失败: {e}"))?;
    Ok((env, payload))
}

/// zstd 压缩（level 1，§2.3）。
pub fn zstd_compress(data: &[u8]) -> Result<Vec<u8>> {
    zstd::stream::encode_all(data, 1).map_err(|e| anyhow!("zstd 压缩失败: {e}"))
}

/// zstd 解压。
pub fn zstd_decompress(data: &[u8]) -> Result<Vec<u8>> {
    zstd::stream::decode_all(data).map_err(|e| anyhow!("zstd 解压失败: {e}"))
}

/// 计算需要的分片总数。
pub fn total_chunks_for(size: u64) -> u32 {
    if size == 0 {
        1
    } else {
        size.div_ceil(CHUNK_SIZE as u64) as u32
    }
}

/// 文本 / 代码类文件（压缩收益高，§2.3）。
pub fn is_text_like(filename: &str) -> bool {
    let ext = std::path::Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "txt"
            | "rs"
            | "py"
            | "js"
            | "ts"
            | "tsx"
            | "jsx"
            | "go"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "cc"
            | "java"
            | "kt"
            | "kts"
            | "swift"
            | "m"
            | "mm"
            | "rb"
            | "pl"
            | "pm"
            | "sh"
            | "bash"
            | "zsh"
            | "ps1"
            | "bat"
            | "cmd"
            | "lua"
            | "sql"
            | "json"
            | "jsonl"
            | "yaml"
            | "yml"
            | "toml"
            | "ini"
            | "cfg"
            | "conf"
            | "env"
            | "md"
            | "markdown"
            | "rst"
            | "tex"
            | "csv"
            | "tsv"
            | "log"
            | "xml"
            | "html"
            | "htm"
            | "css"
            | "scss"
            | "less"
            | "svg"
            | "vue"
            | "svelte"
            | "lock"
    )
}

/// 已压缩 / 不可压格式（§2.3 表格）：图片 / 视频 / 压缩包 / 二进制随机数据。
pub fn is_incompressible(filename: &str) -> bool {
    let ext = std::path::Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        // 图片
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "tiff" | "tif" | "heic" | "heif" | "avif"
        // 视频
        | "mp4" | "mov" | "avi" | "mkv" | "webm" | "m4v" | "flv" | "wmv" | "mpeg" | "mpg"
        // 压缩包
        | "zip" | "7z" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "rar" | "lz4" | "br"
        // 二进制 / 随机数据
        | "exe" | "dll" | "bin" | "so" | "dylib" | "o" | "a" | "lib" | "dat" | "class" | "wasm"
        // 文档容器（内部已压缩）
        | "pdf" | "docx" | "xlsx" | "pptx" | "doc" | "xls" | "ppt"
    )
}

/// 压缩决策（§2.3 压缩策略）：
/// - 小文件（< 1MB）不压（额外开销不划算）
/// - 已压缩格式（图片 / 视频 / 压缩包 / 二进制）一律不压
/// - `api_force == Some(false)`：手动关闭压缩（节省 CPU）
/// - 其余：文本 / 代码类默认开启 zstd level 1（低速或高速均压）
///
/// `slow_link` 保留作语义对齐（白皮书「低速强制文本类压缩」；
/// 默认档已是文本类压缩，故当前与默认等价，保留参数以备策略收紧）。
pub fn should_compress(
    filename: &str,
    size: u64,
    api_force: Option<bool>,
    _slow_link: bool,
) -> bool {
    const MIN_COMPRESS: u64 = 1024 * 1024;
    if size < MIN_COMPRESS {
        return false;
    }
    if is_incompressible(filename) {
        return false;
    }
    if api_force == Some(false) {
        return false;
    }
    // 默认：文本 / 代码类智能压缩
    is_text_like(filename)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frame_roundtrip() {
        let env = Envelope::control(MsgType::Message, "mac", "win", "deadbeef");
        let payload = b"hello world";
        let mut buf = Vec::new();
        write_frame(&mut buf, &env, payload).await.unwrap();
        let mut cursor = std::io::Cursor::new(buf);
        let (got, got_payload) = read_frame(&mut cursor).await.unwrap();
        assert_eq!(got.kind, MsgType::Message);
        assert_eq!(got.from, "mac");
        assert_eq!(got_payload, payload);
    }

    #[test]
    fn zstd_roundtrip() {
        let data = b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaabbbbbbbbbbbbbbbb".repeat(10);
        let c = zstd_compress(&data).unwrap();
        let d = zstd_decompress(&c).unwrap();
        assert_eq!(d, data);
    }

    #[test]
    fn chunks_math() {
        assert_eq!(total_chunks_for(0), 1);
        assert_eq!(total_chunks_for(1), 1);
        assert_eq!(total_chunks_for(CHUNK_SIZE as u64), 1);
        assert_eq!(total_chunks_for(CHUNK_SIZE as u64 + 1), 2);
    }

    #[test]
    fn compress_text_default_on() {
        assert!(should_compress("main.rs", 5 * 1024 * 1024, None, false));
        assert!(should_compress("readme.md", 2_000_000, None, false));
        assert!(should_compress("data.json", 3_000_000, None, false));
    }

    #[test]
    fn compress_incompressible_off() {
        assert!(!should_compress("photo.jpg", 5 * 1024 * 1024, None, false));
        assert!(!should_compress("clip.mp4", 50 * 1024 * 1024, None, false));
        assert!(!should_compress("app.exe", 5 * 1024 * 1024, None, false));
        assert!(!should_compress("doc.pdf", 5 * 1024 * 1024, None, false));
    }

    #[test]
    fn compress_small_off() {
        assert!(!should_compress("tiny.txt", 1024, None, false));
        assert!(!should_compress("tiny.rs", 500_000, None, false));
    }

    #[test]
    fn compress_api_force_overrides() {
        // 显式关闭：即使是文本类也不压
        assert!(!should_compress(
            "main.rs",
            5 * 1024 * 1024,
            Some(false),
            false
        ));
        // 显式开启：文本类正常压（已压缩格式仍不压）
        assert!(should_compress(
            "main.rs",
            5 * 1024 * 1024,
            Some(true),
            false
        ));
        assert!(!should_compress(
            "photo.jpg",
            5 * 1024 * 1024,
            Some(true),
            false
        ));
    }
}
