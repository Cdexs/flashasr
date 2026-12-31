//! Flash 模式同步 HTTP 接口（`POST /v1/asr/flash`）与配套 HTTP 配对 / 词库接口
//! （`POST /v1/terminal/pair`、`GET /v1/wordbook`、`PUT|POST /v1/wordbook`）。
//!
//! 特点：
//! - 复用现有 TLS 1.3 + 证书指纹钉扎 + `Authorization: Bearer <terminal_key>` 终端鉴权；
//! - `POST /v1/asr/flash` 同时支持：
//!   1. `multipart/form-data`（`file` 二进制音频 + 可选 `params` JSON 字符串）；
//!   2. `application/json`（对标千问官方 `qwen3-asr-flash` 的 `input.audio` Data URL / Base64 + `asr_options` + `feiyin`）。
//! - 音频上限对齐千问官方：≤ 5 分钟（300 秒）、原始音频 ≤ 25 MB。

use std::net::IpAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio::io::AsyncRead;

use crate::asr_shared::pairing::{AuthError, TerminalStore};
use crate::asr_shared::settings::ServiceMode;
use crate::audio::{self, AudioError};
use crate::frame::{EndPayload, Frame, Kind, OpenParams, ResultPayload};
use crate::status::{self, HttpHead};
use crate::ws::Shared;

/// `application/json` 请求体上限（容纳 25 MB 音频 Base64 膨胀 ~33.4 MB + 参数余量）。
const MAX_JSON_BODY: usize = 36 * 1024 * 1024;
/// `multipart/form-data` 请求体上限（25 MB 音频 + 表单边界与参数余量）。
const MAX_MULTIPART_BODY: usize = 26 * 1024 * 1024;
/// 普通管理 HTTP 请求体上限（1 MB）。
const MAX_MGMT_BODY: usize = 1024 * 1024;
/// 单次 Flash 识别最长等待时间（5 分钟长音频在 CPU/核显下需预留充足时间）。
const FLASH_RECOGNIZE_TIMEOUT: Duration = Duration::from_secs(300);
/// IPC `Audio` 分片大小（256 KB，远小于 `frame::MAX_FRAME = 1 MB`）。
const IPC_AUDIO_CHUNK_BYTES: usize = 256 * 1024;

fn err_resp(code: u16, reason: &str, err_code: &str, message: &str) -> Vec<u8> {
    status::http_response(
        code,
        reason,
        &json!({
            "error": err_code,
            "message": message,
        }),
    )
}

fn now_ts() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn net_kind(ip: IpAddr) -> &'static str {
    if ip.is_loopback() {
        return "lan";
    }
    match ip {
        IpAddr::V4(v4) if v4.is_private() || v4.is_link_local() => "lan",
        IpAddr::V6(v6) if v6.is_unique_local() || v6.is_unicast_link_local() => "lan",
        _ => "wan",
    }
}

fn local_from_loopback(is_local: bool, ip: IpAddr) -> Result<(), AuthError> {
    if is_local && !ip.is_loopback() {
        Err(AuthError::InvalidKey)
    } else {
        Ok(())
    }
}

fn parse_query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key && !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn chinese_script(v: &Value) -> Option<bool> {
    match v.as_str()?.trim().to_ascii_lowercase().as_str() {
        "traditional" | "hant" => Some(true),
        "simplified" | "hans" => Some(false),
        _ => None,
    }
}

fn vocabulary_list(v: Option<&Value>) -> Vec<String> {
    let Some(arr) = v.and_then(|x| x.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|x| {
            x.as_str()
                .or_else(|| x.get("text").and_then(|t| t.as_str()))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .collect()
}

/// 从 `Content-Type: multipart/form-data; boundary=...` 中提取 boundary 字节。
fn parse_multipart_boundary(content_type: &str) -> Option<String> {
    for part in content_type.split(';').skip(1) {
        let part = part.trim();
        if let Some(rest) = part
            .strip_prefix("boundary=")
            .or_else(|| part.strip_prefix("BOUNDARY="))
        {
            let b = rest.trim().trim_matches('"');
            if !b.is_empty() {
                return Some(b.to_string());
            }
        }
    }
    None
}

struct MultipartPart<'a> {
    name: String,
    filename: Option<String>,
    content_type: Option<String>,
    data: &'a [u8],
}

fn parse_multipart<'a>(body: &'a [u8], boundary: &str) -> Result<Vec<MultipartPart<'a>>, String> {
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let mut parts = Vec::new();
    let mut pos = 0usize;

    // 定位第一个 boundary
    let first = find_subslice(&body[pos..], delim_bytes)
        .ok_or_else(|| "missing multipart boundary".to_string())?;
    pos += first + delim_bytes.len();

    loop {
        if body[pos..].starts_with(b"--") {
            break; // 结束标记 `--boundary--`
        }
        if body[pos..].starts_with(b"\r\n") {
            pos += 2;
        } else if body[pos..].starts_with(b"\n") {
            pos += 1;
        } else {
            break;
        }
        let header_end = find_subslice(&body[pos..], b"\r\n\r\n")
            .ok_or_else(|| "malformed multipart headers".to_string())?;
        let header_str = std::str::from_utf8(&body[pos..pos + header_end])
            .map_err(|_| "non-utf8 multipart headers".to_string())?;
        pos += header_end + 4;

        let next_delim = find_subslice(&body[pos..], delim_bytes)
            .ok_or_else(|| "unterminated multipart part".to_string())?;
        let mut data_end = pos + next_delim;
        if data_end >= pos + 2 && &body[data_end - 2..data_end] == b"\r\n" {
            data_end -= 2;
        } else if data_end >= pos + 1 && body[data_end - 1] == b'\n' {
            data_end -= 1;
        }
        let data = &body[pos..data_end];
        pos += next_delim + delim_bytes.len();

        let mut name = String::new();
        let mut filename = None;
        let mut content_type = None;
        for line in header_str.split("\r\n") {
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            let k = k.trim();
            let v = v.trim();
            if k.eq_ignore_ascii_case("content-disposition") {
                for seg in v.split(';') {
                    let seg = seg.trim();
                    if let Some(val) = seg.strip_prefix("name=") {
                        name = val.trim().trim_matches('"').to_string();
                    } else if let Some(val) = seg.strip_prefix("filename=") {
                        let f = val.trim().trim_matches('"');
                        if !f.is_empty() {
                            filename = Some(f.to_string());
                        }
                    }
                }
            } else if k.eq_ignore_ascii_case("content-type") {
                content_type = Some(v.to_string());
            }
        }
        if !name.is_empty() {
            parts.push(MultipartPart {
                name,
                filename,
                content_type,
                data,
            });
        }
    }
    Ok(parts)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// 终端身份校验（HTTP 无持久连接状态，每次按 Bearer key + 可选身份字段校验/绑定）。
fn authorize_http(
    shared: &Shared,
    ip: IpAddr,
    key: &str,
    user_id: Option<&str>,
    device_id: &str,
    device_name: &str,
    pair_code: Option<&str>,
) -> Result<(String, String), AuthError> {
    let now = now_ts();
    let net = net_kind(ip);
    shared.authorize_http_terminal(
        key,
        ip,
        user_id,
        device_id,
        device_name,
        pair_code,
        now,
        net,
    )
}

/// `POST /v1/terminal/pair`（HTTP 版终端配对）。
pub async fn handle_pair_terminal<S: AsyncRead + Unpin>(
    shared: &Shared,
    ip: IpAddr,
    key: &str,
    head: &HttpHead,
    stream: &mut S,
) -> Vec<u8> {
    let body = match tokio::time::timeout(
        Duration::from_secs(15),
        status::read_http_body(stream, head, MAX_MGMT_BODY),
    )
    .await
    {
        Ok(Ok(b)) => b,
        Ok(Err(code)) => return err_resp(413, "Payload Too Large", code, "request body error"),
        Err(_) => return err_resp(408, "Request Timeout", "InvalidParameter", "body timeout"),
    };
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return err_resp(400, "Bad Request", "InvalidParameter", "bad json"),
    };
    let fy = if v["feiyin"].is_object() {
        &v["feiyin"]
    } else {
        &v
    };
    let uid = fy["user_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let did = fy["device_id"].as_str().unwrap_or("").trim();
    let dname = fy["device_name"].as_str().unwrap_or("").trim();
    let pin = fy["pair_code"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match authorize_http(shared, ip, key, uid, did, dname, pin) {
        Ok((terminal_id, effective_uid)) => status::http_response(
            200,
            "OK",
            &json!({
                "paired": true,
                "terminal_id": terminal_id,
                "user_id": effective_uid,
                "device_id": did,
            }),
        ),
        Err(e) => {
            shared.fail(ip);
            err_resp(401, "Unauthorized", e.code(), "terminal pairing failed")
        }
    }
}

/// `GET /v1/wordbook`（HTTP 版查询当前用户词库）。
pub fn handle_get_wordbook(shared: &Shared, ip: IpAddr, key: &str, head: &HttpHead) -> Vec<u8> {
    let q_uid = parse_query_param(&head.query, "user_id");
    let (_, effective_uid) = match authorize_http(shared, ip, key, q_uid.as_deref(), "", "", None) {
        Ok(v) => v,
        Err(e) => {
            shared.fail(ip);
            return err_resp(401, "Unauthorized", e.code(), "terminal not authorized");
        }
    };
    if effective_uid.is_empty() {
        return err_resp(400, "Bad Request", "InvalidUserId", "user_id is required");
    }
    match crate::wordbook::db::get_user_wordbook(&effective_uid) {
        Ok(wb) => status::http_response(
            200,
            "OK",
            &json!({
                "user_id": wb.user_id,
                "user_count": wb.user_words.len(),
                "system_count": wb.system_words.len(),
                "user_words": wb.user_words,
                "system_words": wb.system_words,
                "entries": wb.entries,
            }),
        ),
        Err(e) => {
            log::warn!("[flashasr] HTTP get-wordbook failed for {effective_uid}: {e}");
            err_resp(
                500,
                "Internal Server Error",
                "InternalError",
                "wordbook load failed",
            )
        }
    }
}

/// `PUT /v1/wordbook` 或 `POST /v1/wordbook`（HTTP 版更新用户词条）。
pub async fn handle_update_wordbook<S: AsyncRead + Unpin>(
    shared: &Shared,
    ip: IpAddr,
    key: &str,
    head: &HttpHead,
    stream: &mut S,
) -> Vec<u8> {
    let body = match tokio::time::timeout(
        Duration::from_secs(15),
        status::read_http_body(stream, head, MAX_MGMT_BODY),
    )
    .await
    {
        Ok(Ok(b)) => b,
        Ok(Err(code)) => return err_resp(413, "Payload Too Large", code, "request body error"),
        Err(_) => return err_resp(408, "Request Timeout", "InvalidParameter", "body timeout"),
    };
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return err_resp(400, "Bad Request", "InvalidParameter", "bad json"),
    };
    if v.get("system_words").is_some() {
        return err_resp(
            400,
            "Bad Request",
            "InvalidParameter",
            "system wordbook cannot be updated by client",
        );
    }
    let fy = if v["feiyin"].is_object() {
        &v["feiyin"]
    } else {
        &v
    };
    let uid = fy["user_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (_, effective_uid) = match authorize_http(shared, ip, key, uid, "", "", None) {
        Ok(v) => v,
        Err(e) => {
            shared.fail(ip);
            return err_resp(401, "Unauthorized", e.code(), "terminal not authorized");
        }
    };
    if effective_uid.is_empty() {
        return err_resp(400, "Bad Request", "InvalidUserId", "user_id is required");
    }
    let words_val = v.get("user_words").or_else(|| v.get("words"));
    let Some(arr) = words_val.and_then(|x| x.as_array()) else {
        return err_resp(
            400,
            "Bad Request",
            "InvalidParameter",
            "user_words array is required",
        );
    };
    let mut words = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return err_resp(
                400,
                "Bad Request",
                "InvalidParameter",
                "user_words elements must be strings",
            );
        };
        words.push(s.to_string());
    }
    match crate::wordbook::db::replace_user_words(&effective_uid, &words) {
        Ok(wb) => status::http_response(
            200,
            "OK",
            &json!({
                "user_id": wb.user_id,
                "user_count": wb.user_words.len(),
                "system_count": wb.system_words.len(),
                "user_words": wb.user_words,
                "system_words": wb.system_words,
            }),
        ),
        Err(e) => {
            log::warn!("[flashasr] HTTP update-wordbook failed for {effective_uid}: {e}");
            err_resp(
                500,
                "Internal Server Error",
                "InternalError",
                "wordbook update failed",
            )
        }
    }
}

/// `POST /v1/asr/flash`：同步整段音频极速识别（支持 multipart 文件直传与 JSON Base64 Data URL）。
pub async fn handle_flash_asr<S: AsyncRead + Unpin>(
    shared: &Shared,
    ip: IpAddr,
    key: &str,
    head: &HttpHead,
    stream: &mut S,
) -> Vec<u8> {
    // 1. 严格模式互斥：仅在 Flash 模式下受理。
    if shared.mode != ServiceMode::Flash {
        return err_resp(
            409,
            "Conflict",
            "ModeMismatch",
            "service is running in realtime mode; switch to flash mode to use /v1/asr/flash",
        );
    }
    if shared.paused() {
        return err_resp(
            503,
            "Service Unavailable",
            "ServicePaused",
            "service is paused",
        );
    }

    // 2. 按 Content-Type 决定最大请求体上限并读取 Body。
    let ct_lower = head.content_type.to_ascii_lowercase();
    let is_multipart = ct_lower.starts_with("multipart/form-data");
    let max_body = if is_multipart {
        MAX_MULTIPART_BODY
    } else {
        MAX_JSON_BODY
    };
    let body = match tokio::time::timeout(
        Duration::from_secs(60),
        status::read_http_body(stream, head, max_body),
    )
    .await
    {
        Ok(Ok(b)) => b,
        Ok(Err("PayloadTooLarge")) => {
            return err_resp(
                413,
                "Payload Too Large",
                "PayloadTooLarge",
                "request body exceeds 25 MB audio limit",
            );
        }
        Ok(Err(_)) => {
            return err_resp(
                400,
                "Bad Request",
                "InvalidParameter",
                "failed to read body",
            );
        }
        Err(_) => {
            return err_resp(
                408,
                "Request Timeout",
                "InvalidParameter",
                "timed out reading request body",
            );
        }
    };

    // 3. 解析音频与参数对象（双输入格式）。
    let (pcm16k, params_json): (Vec<i16>, Value) = if is_multipart {
        let Some(boundary) = parse_multipart_boundary(&head.content_type) else {
            return err_resp(
                400,
                "Bad Request",
                "InvalidParameter",
                "missing multipart boundary",
            );
        };
        let parts = match parse_multipart(&body, &boundary) {
            Ok(p) => p,
            Err(e) => return err_resp(400, "Bad Request", "InvalidParameter", &e),
        };
        let mut file_part: Option<&MultipartPart<'_>> = None;
        let mut params_val = json!({});
        for p in &parts {
            if p.name == "file" || p.name == "audio" {
                file_part = Some(p);
            } else if p.name == "params" || p.name == "parameters" {
                if let Ok(v) = serde_json::from_slice::<Value>(p.data) {
                    params_val = v;
                } else {
                    return err_resp(
                        400,
                        "Bad Request",
                        "InvalidParameter",
                        "invalid JSON in multipart params field",
                    );
                }
            }
        }
        let Some(fp) = file_part else {
            return err_resp(
                400,
                "Bad Request",
                "InvalidParameter",
                "missing multipart 'file' audio field",
            );
        };
        let ext_from_name = fp
            .filename
            .as_deref()
            .and_then(|f| f.rsplit('.').next())
            .filter(|e| !e.is_empty());
        let ext_from_mime = fp.content_type.as_deref().and_then(audio::mime_to_ext);
        let fmt_param = params_val["input"]["format"]
            .as_str()
            .or_else(|| params_val["format"].as_str());
        let sr_param = params_val["input"]["sample_rate"]
            .as_u64()
            .or_else(|| params_val["sample_rate"].as_u64())
            .map(|n| n as u32);
        let fmt_hint = fmt_param.or(ext_from_name).or(ext_from_mime);
        match audio::decode_to_pcm16k(fp.data, fmt_hint, sr_param) {
            Ok(samples) => (samples, params_val),
            Err(e) => return audio_err_resp(e),
        }
    } else {
        let v: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => {
                return err_resp(400, "Bad Request", "InvalidParameter", "invalid JSON body");
            }
        };
        // 兼容两种 JSON 位置：
        // ① `input.audio`（简写）
        // ② 千问官方 DashScope `input.messages[].content[].audio`
        let audio_str = v["input"]["audio"]
            .as_str()
            .or_else(|| extract_dashscope_audio(&v));
        let Some(audio_str) = audio_str else {
            return err_resp(
                400,
                "Bad Request",
                "InvalidParameter",
                "missing input.audio (base64 or data URL)",
            );
        };
        let fmt_hint = v["input"]["format"]
            .as_str()
            .or_else(|| v["format"].as_str());
        let sr_hint = v["input"]["sample_rate"]
            .as_u64()
            .or_else(|| v["sample_rate"].as_u64())
            .map(|n| n as u32);
        match audio::decode_base64_audio(audio_str, fmt_hint, sr_hint) {
            Ok(samples) => (samples, v),
            Err(e) => return audio_err_resp(e),
        }
    };

    // 4. 鉴权并解析用户与设备维度（允许本机/已绑定终端省略 device_id）。
    let fy = if params_json["feiyin"].is_object() {
        &params_json["feiyin"]
    } else if params_json["parameters"]["feiyin"].is_object() {
        &params_json["parameters"]["feiyin"]
    } else {
        &Value::Null
    };
    let req_uid = fy["user_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let req_did = fy["device_id"].as_str().unwrap_or("").trim();
    let req_dname = fy["device_name"].as_str().unwrap_or("").trim();
    let req_pin = fy["pair_code"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (terminal_id, effective_uid) =
        match authorize_http(shared, ip, key, req_uid, req_did, req_dname, req_pin) {
            Ok(v) => v,
            Err(e) => {
                shared.fail(ip);
                return err_resp(401, "Unauthorized", e.code(), "terminal not authorized");
            }
        };

    // 5. 映射请求参数到 OpenParams（同时兼容千问官方 `asr_options` 与 FlashASR `feiyin`）。
    let asr_opts = if params_json["asr_options"].is_object() {
        &params_json["asr_options"]
    } else if params_json["parameters"]["asr_options"].is_object() {
        &params_json["parameters"]["asr_options"]
    } else {
        &Value::Null
    };
    let language = asr_opts["language"]
        .as_str()
        .or_else(|| params_json["language"].as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let context = asr_opts["context"]
        .as_str()
        .or_else(|| extract_dashscope_system(&params_json))
        .unwrap_or("")
        .trim()
        .to_string();
    let itn = asr_opts["enable_itn"]
        .as_bool()
        .or_else(|| params_json["inverse_text_normalization_enabled"].as_bool())
        .or_else(|| params_json["parameters"]["inverse_text_normalization_enabled"].as_bool())
        .unwrap_or(true);
    let punctuation = fy["punctuation_prediction_enabled"]
        .as_bool()
        .or_else(|| params_json["punctuation_prediction_enabled"].as_bool())
        .or_else(|| params_json["parameters"]["punctuation_prediction_enabled"].as_bool())
        .unwrap_or(true);
    let translate = fy["translation_enabled"]
        .as_bool()
        .or_else(|| params_json["translation_enabled"].as_bool())
        .or_else(|| params_json["parameters"]["translation_enabled"].as_bool())
        .unwrap_or(false);
    let strip_trailing = fy["strip_trailing_punct"].as_bool().unwrap_or(false);
    let traditional = chinese_script(&fy["chinese_script"]);
    let optimize = fy["output_optimization_enabled"].as_bool().unwrap_or(false);
    let word_times = fy["word_times"]
        .as_bool()
        .or_else(|| params_json["word_times"].as_bool())
        .unwrap_or(false);
    let enhanced_disfluency = fy["enhanced_disfluency"].as_bool().unwrap_or(false);
    let scene = fy["scene"]
        .is_object()
        .then(|| serde_json::from_value(fy["scene"].clone()).ok())
        .flatten();
    let vocabulary = vocabulary_list(
        fy.get("vocabulary")
            .or_else(|| params_json.get("vocabulary"))
            .or_else(|| params_json["parameters"].get("vocabulary")),
    );

    let open_params = OpenParams {
        user_id: effective_uid,
        device_id: req_did.to_string(),
        device_name: req_dname.to_string(),
        terminal_id,
        vocabulary,
        itn,
        punctuation,
        translate,
        strip_trailing,
        traditional,
        optimize,
        scene,
        word_times,
        enhanced_disfluency,
        flash: true,
        language,
        context,
    };

    // 6. 打开引擎会话、分片发送 PCM、收终稿。
    let (session_id, mut rx) = shared.core.open(&open_params);
    let pcm_bytes = audio::pcm_i16_to_le_bytes(&pcm16k);
    for chunk in pcm_bytes.chunks(IPC_AUDIO_CHUNK_BYTES) {
        shared
            .core
            .send(Frame::new(Kind::Audio, session_id, chunk.to_vec()));
    }
    shared
        .core
        .send(Frame::new(Kind::Finish, session_id, Vec::new()));

    let mut final_result: Option<ResultPayload> = None;
    let mut final_end: Option<EndPayload> = None;
    let wait_res = tokio::time::timeout(FLASH_RECOGNIZE_TIMEOUT, async {
        while let Some(f) = rx.recv().await {
            match f.kind {
                Kind::Result => {
                    if let Ok(r) = serde_json::from_slice::<ResultPayload>(&f.body) {
                        if r.is_final {
                            final_result = Some(r);
                        }
                    }
                }
                Kind::End => {
                    final_end = serde_json::from_slice::<EndPayload>(&f.body).ok();
                    break;
                }
                _ => {}
            }
        }
    })
    .await;

    if wait_res.is_err() {
        shared.core.close(session_id);
        return err_resp(
            504,
            "Gateway Timeout",
            "InternalError",
            "flash transcription timed out",
        );
    }

    let end = final_end.unwrap_or_default();
    if !end.error.is_empty() {
        let (http_code, reason, err_code) = match end.error.as_str() {
            "not_ready" => (503, "Service Unavailable", "ModelNotReady"),
            "capacity" => (503, "Service Unavailable", "ServiceBusy"),
            "mode_mismatch" => (409, "Conflict", "ModeMismatch"),
            "engine_restarted" => (503, "Service Unavailable", "EngineRestarted"),
            "bad_request" => (400, "Bad Request", "InvalidParameter"),
            _ => (500, "Internal Server Error", "InternalError"),
        };
        return err_resp(http_code, reason, err_code, &end.error);
    }

    let res = final_result.unwrap_or_default();
    let audio_ms = (pcm16k.len() as f64 / audio::TARGET_SAMPLE_RATE as f64 * 1000.0).round() as u64;
    let translations = match res.translation {
        Some(tr) => json!([{ "lang": tr.lang, "text": tr.text }]),
        None => json!([]),
    };
    let request_id = format!("flash-{session_id}");
    status::http_response(
        200,
        "OK",
        &json!({
            "request_id": request_id,
            "model": "qwen3-asr-1.7b-flash",
            "language": res.language,
            "text": res.text,
            "sentences": res.sentences,
            "translations": translations,
            "feiyin": {
                "wordbook_hits": res.wordbook_hits,
                "learn_suggestions": res.learn_suggestions,
                "optimization_skipped": res.optimization_skipped,
            },
            "usage": {
                "audio_ms": audio_ms,
                "speech_ms": end.speech_ms,
                "decode_ms": end.decode_ms,
                "align_ms": end.align_ms,
            }
        }),
    )
}

fn audio_err_resp(e: AudioError) -> Vec<u8> {
    let (code, reason) = e.http_status();
    err_resp(code, reason, e.code(), e.message())
}

/// 兼容千问官方 DashScope `input.messages[role=user].content[].audio`。
fn extract_dashscope_audio(v: &Value) -> Option<&str> {
    let msgs = v["input"]["messages"].as_array()?;
    for m in msgs {
        if m["role"].as_str() == Some("user") {
            if let Some(arr) = m["content"].as_array() {
                for item in arr {
                    if let Some(a) = item["audio"].as_str() {
                        return Some(a);
                    }
                }
            }
        }
    }
    None
}

/// 兼容千问官方 DashScope `input.messages[role=system].content[].text`（热词/上下文）。
fn extract_dashscope_system(v: &Value) -> Option<&str> {
    let msgs = v["input"]["messages"].as_array()?;
    for m in msgs {
        if m["role"].as_str() == Some("system") {
            if let Some(s) = m["content"].as_str() {
                return Some(s);
            }
            if let Some(arr) = m["content"].as_array() {
                for item in arr {
                    if let Some(t) = item["text"].as_str() {
                        return Some(t);
                    }
                }
            }
        }
    }
    None
}

/// 仅对 `TerminalStore` 的校验封装（避免外部调用遗漏本机 loopback 校验）。
pub fn check_http_key(
    store: &TerminalStore,
    key: &str,
    ip: IpAddr,
    now: i64,
) -> Result<String, AuthError> {
    let t = store.check_key(key, now)?;
    local_from_loopback(t.local, ip)?;
    Ok(t.id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multipart_form_with_file_and_params() {
        let boundary = "----FlashBoundary123";
        let body = format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"params\"\r\n\
             Content-Type: application/json\r\n\r\n\
             {{\"feiyin\":{{\"word_times\":true}}}}\r\n\
             --{boundary}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"test.wav\"\r\n\
             Content-Type: audio/wav\r\n\r\n\
             RIFFDATA\r\n\
             --{boundary}--\r\n"
        );
        let parts = parse_multipart(body.as_bytes(), boundary).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].name, "params");
        assert_eq!(parts[1].name, "file");
        assert_eq!(parts[1].filename.as_deref(), Some("test.wav"));
        assert_eq!(parts[1].content_type.as_deref(), Some("audio/wav"));
        assert_eq!(parts[1].data, b"RIFFDATA");
    }

    #[test]
    fn extracts_dashscope_messages_audio_and_system() {
        let v = json!({
            "model": "qwen3-asr-flash",
            "input": {
                "messages": [
                    { "role": "system", "content": [{ "text": "FlashASR 飞音" }] },
                    { "role": "user", "content": [{ "audio": "data:audio/wav;base64,AAAA" }] }
                ]
            }
        });
        assert_eq!(
            extract_dashscope_audio(&v),
            Some("data:audio/wav;base64,AAAA")
        );
        assert_eq!(extract_dashscope_system(&v), Some("FlashASR 飞音"));
    }
}
