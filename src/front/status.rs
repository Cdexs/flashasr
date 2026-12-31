//! FLASH-P2-04：`GET /v1/status`（与 WebSocket 同一 TLS 端口）。
//!
//! 做法：TLS 握手后先读完请求头。是 `GET /v1/status` ⇒ 验终端 key 后回 JSON、断开；否则把已读字节
//! 原样「倒回」（[`Rewind`]）交给 WebSocket 握手 —— 对 WebSocket 终端完全透明。
//!
//! 返回内容（终端据此决定能不能发识别、要不要提示升级 / 稍后再试）：
//! `{"service":"flashasr","version":"0.1.0","protocol":1,"engine_online":true,"local_realtime_ready":true,
//!   "llm_configured":false,"paused":false,"max_sessions":8,"active_sessions":1,"free_sessions":7}`
//!
//! `max_sessions` = 同时识别路数上限（引擎模型加载完时按空闲显存估算，硬顶 8）；`active_sessions` = 前台
//! 此刻正在进行的识别路数；`free_sessions` = 二者之差（不小于 0）。

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};

/// 对外协议版本（`docs/ASR-PROTOCOL.md` v1）。
pub const PROTOCOL_VERSION: u32 = 1;
/// 请求头最长字节数（WebSocket 升级头远小于此）。
const MAX_HEAD: usize = 16 * 1024;

/// 已读出的字节先吐回去，再接着读底层流；写直通。
pub struct Rewind<S> {
    pre: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S> Rewind<S> {
    pub fn new(pre: Vec<u8>, inner: S) -> Self {
        Self { pre, pos: 0, inner }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Rewind<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.pos < self.pre.len() {
            let n = (self.pre.len() - self.pos).min(buf.remaining());
            let (pos, end) = (self.pos, self.pos + n);
            buf.put_slice(&self.pre[pos..end]);
            self.pos = end;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Rewind<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// 读到请求头结束（`\r\n\r\n`）为止；多读进来的字节一并返回（倒回时一起吐出）。
/// 连接关闭 / 超长 ⇒ 已读部分照返回（交给 WebSocket 握手去判失败）。
pub async fn read_head<S: AsyncRead + Unpin>(s: &mut S) -> io::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < MAX_HEAD {
        let n = s.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(buf)
}

/// 普通 HTTP 接口（非 WebSocket）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Api {
    /// `GET /v1/status`
    Status,
    /// `POST /v1/profile/voiceprint/reset`（FLASH-P2-05：重置调用方终端自己的声纹）
    VoiceprintReset,
    /// `POST /v1/asr/flash`（Flash 极速转写：同步传入整段音频，返回文本与可选时间码）
    FlashAsr,
    /// `POST /v1/terminal/pair`（HTTP 版终端配对绑定，与 WS `pair-terminal` 对等）
    PairTerminal,
    /// `GET /v1/wordbook`（HTTP 版查询用户词库，与 WS `get-wordbook` 对等）
    GetWordbook,
    /// `PUT /v1/wordbook` 或 `POST /v1/wordbook`（HTTP 版更新用户词库，与 WS `update-wordbook` 对等）
    UpdateWordbook,
}

/// 解析后的 HTTP 请求头元数据（供 HTTP 接口处理器读取 Body 与鉴权）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpHead {
    pub api: Api,
    pub bearer_key: Option<String>,
    pub content_type: String,
    pub content_length: usize,
    pub query: String,
    /// 紧跟 `\r\n\r\n` 之后已被 `read_head` 预读进来的 Body 前缀字节。
    pub body_prefix: Vec<u8>,
}

/// 请求是本模块的 HTTP 接口 ⇒ `Some(HttpHead)`；不是 ⇒ `None`（按 WebSocket 处理）。
pub fn parse_http_head(head: &[u8]) -> Option<HttpHead> {
    let sep = head.windows(4).position(|w| w == b"\r\n\r\n")?;
    let text = std::str::from_utf8(&head[..sep]).ok()?;
    let mut lines = text.split("\r\n");
    let mut first = lines.next()?.split_whitespace();
    let (method, target) = (first.next()?, first.next()?);
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let api = match (method.to_ascii_uppercase().as_str(), path) {
        ("GET", "/v1/status") => Api::Status,
        ("POST", "/v1/profile/voiceprint/reset") => Api::VoiceprintReset,
        ("POST", "/v1/asr/flash") => Api::FlashAsr,
        ("POST", "/v1/terminal/pair") => Api::PairTerminal,
        ("GET", "/v1/wordbook") => Api::GetWordbook,
        ("PUT", "/v1/wordbook") | ("POST", "/v1/wordbook") => Api::UpdateWordbook,
        _ => return None,
    };
    let mut bearer_key = None;
    let mut content_type = String::new();
    let mut content_length = 0usize;
    for l in lines {
        if l.is_empty() {
            break;
        }
        let Some((k, v)) = l.split_once(':') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim();
        if k.eq_ignore_ascii_case("authorization") {
            if let Some((scheme, key)) = v.split_once(' ') {
                if scheme.eq_ignore_ascii_case("bearer") {
                    bearer_key = Some(key.trim().to_string());
                }
            }
        } else if k.eq_ignore_ascii_case("content-type") {
            content_type = v.to_string();
        } else if k.eq_ignore_ascii_case("content-length") {
            content_length = v.parse::<usize>().unwrap_or(0);
        }
    }
    Some(HttpHead {
        api,
        bearer_key,
        content_type,
        content_length,
        query: query.to_string(),
        body_prefix: head[sep + 4..].to_vec(),
    })
}

/// 兼容既有单测与快捷查询：仅返回 `(Api, Option<bearer_key>)`。
#[allow(dead_code)]
pub fn api_request(head: &[u8]) -> Option<(Api, Option<String>)> {
    parse_http_head(head).map(|h| (h.api, h.bearer_key))
}

/// 按 `Content-Length` 读取完整 HTTP Body（拼接已预读的 `body_prefix`）；超出 `max_bytes` 立即拒绝。
pub async fn read_http_body<S: AsyncRead + Unpin>(
    s: &mut S,
    head: &HttpHead,
    max_bytes: usize,
) -> Result<Vec<u8>, &'static str> {
    if head.content_length > max_bytes {
        return Err("PayloadTooLarge");
    }
    if head.content_length == 0 {
        return Ok(Vec::new());
    }
    let mut body = Vec::with_capacity(head.content_length.min(max_bytes));
    let take = head.body_prefix.len().min(head.content_length);
    body.extend_from_slice(&head.body_prefix[..take]);
    let mut chunk = vec![0u8; 16 * 1024];
    while body.len() < head.content_length {
        let want = (head.content_length - body.len()).min(chunk.len());
        let n = s
            .read(&mut chunk[..want])
            .await
            .map_err(|_| "InvalidParameter")?;
        if n == 0 {
            return Err("InvalidParameter");
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Ok(body)
}

/// 状态内容（纯函数，便于单测）。
#[allow(clippy::too_many_arguments)]
pub fn status_body(
    mode: crate::asr_shared::settings::ServiceMode,
    engine_online: bool,
    local_realtime_ready: bool,
    flash_ready: bool,
    llm: bool,
    paused: bool,
    max_sessions: usize,
    active_sessions: usize,
) -> Value {
    use crate::asr_shared::settings::ServiceMode;
    let active_ready = match mode {
        ServiceMode::Realtime => local_realtime_ready,
        ServiceMode::Flash => flash_ready,
    };
    // 上限只在当前启动模式模型就绪时有意义（没就绪 ⇒ 0：此刻一路也开不了）。
    let max_sessions = if engine_online && active_ready {
        max_sessions
    } else {
        0
    };
    json!({
        "service": "flashasr",
        "version": env!("CARGO_PKG_VERSION"),
        "protocol": PROTOCOL_VERSION,
        "mode": mode.as_str(),
        "engine_online": engine_online,
        "local_realtime_ready": engine_online && local_realtime_ready,
        "flash_ready": engine_online && flash_ready,
        "llm_configured": engine_online && llm,
        "paused": paused,
        "max_sessions": max_sessions,
        "active_sessions": active_sessions,
        "free_sessions": max_sessions.saturating_sub(active_sessions),
    })
}

/// 组一个完整的 HTTP/1.1 响应（`Connection: close`）。
pub fn http_response(code: u16, reason: &str, body: &Value) -> Vec<u8> {
    let body = body.to_string();
    format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_api_requests_and_key() {
        let h = b"GET /v1/status HTTP/1.1\r\nHost: a\r\nAuthorization: Bearer ABC-123\r\n\r\n";
        assert_eq!(
            api_request(h),
            Some((Api::Status, Some("ABC-123".to_string())))
        );
        let h = b"GET /v1/status?x=1 HTTP/1.1\r\nHost: a\r\n\r\n";
        assert_eq!(api_request(h), Some((Api::Status, None)), "没带 key");
        let h = b"POST /v1/profile/voiceprint/reset HTTP/1.1\r\nAuthorization: bearer K\r\n\r\n";
        assert_eq!(
            api_request(h),
            Some((Api::VoiceprintReset, Some("K".to_string())))
        );
        let h = b"POST /v1/asr/flash HTTP/1.1\r\nAuthorization: Bearer FK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}";
        let parsed = parse_http_head(h).unwrap();
        assert_eq!(parsed.api, Api::FlashAsr);
        assert_eq!(parsed.bearer_key.as_deref(), Some("FK"));
        assert_eq!(parsed.content_length, 2);
        assert_eq!(parsed.body_prefix, b"{}");
        assert_eq!(
            api_request(b"POST /v1/terminal/pair HTTP/1.1\r\nAuthorization: Bearer K\r\n\r\n"),
            Some((Api::PairTerminal, Some("K".to_string())))
        );
        assert_eq!(
            api_request(b"GET /v1/wordbook?user_id=u1 HTTP/1.1\r\nAuthorization: Bearer K\r\n\r\n"),
            Some((Api::GetWordbook, Some("K".to_string())))
        );
        assert_eq!(
            api_request(b"PUT /v1/wordbook HTTP/1.1\r\nAuthorization: Bearer K\r\n\r\n"),
            Some((Api::UpdateWordbook, Some("K".to_string())))
        );
        let h = b"GET /api-ws/v1/inference HTTP/1.1\r\nUpgrade: websocket\r\n\r\n";
        assert_eq!(api_request(h), None, "WebSocket 升级不归这里");
        assert_eq!(api_request(b"POST /v1/status HTTP/1.1\r\n\r\n"), None);
        assert_eq!(
            api_request(b"GET /v1/profile/voiceprint/reset HTTP/1.1\r\n\r\n"),
            None
        );
        assert_eq!(api_request(b"\xff\xfe"), None);
    }

    #[test]
    fn body_hides_engine_details_when_offline() {
        use crate::asr_shared::settings::ServiceMode;
        let b = status_body(ServiceMode::Realtime, false, true, false, true, false, 8, 0);
        assert_eq!(b["mode"], "realtime");
        assert_eq!(b["engine_online"], false);
        assert_eq!(b["local_realtime_ready"], false, "引擎不在线时不报就绪");
        assert_eq!(b["flash_ready"], false);
        assert_eq!(b["llm_configured"], false);
        assert_eq!(b["max_sessions"], 0, "引擎不在线 ⇒ 一路也开不了");
        assert_eq!(b["free_sessions"], 0);
        let b = status_body(ServiceMode::Realtime, true, true, false, false, true, 8, 3);
        assert_eq!(b["local_realtime_ready"], true);
        assert_eq!(b["flash_ready"], false);
        assert_eq!(b["paused"], true);
        assert_eq!(b["max_sessions"], 8);
        assert_eq!(b["active_sessions"], 3);
        assert_eq!(b["free_sessions"], 5);
        let b = status_body(ServiceMode::Flash, true, false, true, true, false, 4, 1);
        assert_eq!(b["mode"], "flash");
        assert_eq!(b["local_realtime_ready"], false);
        assert_eq!(b["flash_ready"], true);
        assert_eq!(b["max_sessions"], 4);
        assert_eq!(b["free_sessions"], 3);
        let b = status_body(ServiceMode::Realtime, true, true, false, false, false, 2, 3);
        assert_eq!(b["free_sessions"], 0, "超出上限不出负数");
        assert_eq!(b["protocol"], PROTOCOL_VERSION);
    }

    #[test]
    fn http_response_has_length() {
        let r = String::from_utf8(http_response(200, "OK", &json!({"a": 1}))).unwrap();
        assert!(r.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(r.contains("Content-Length: 7\r\n"));
        assert!(r.ends_with("\r\n\r\n{\"a\":1}"));
    }

    /// 倒回：先吐出已读字节，再接着读底层流 —— WebSocket 握手看到的是完整原始字节。
    #[tokio::test]
    async fn rewind_replays_then_continues() {
        let inner: &[u8] = b" world";
        let mut r = Rewind::new(b"hello".to_vec(), inner);
        let mut out = String::new();
        r.read_to_string(&mut out).await.unwrap();
        assert_eq!(out, "hello world");
    }
}
