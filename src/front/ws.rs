//! 对外 `wss://` 识别协议：照阿里云百炼 `run-task` 双工协议（设计 §4），第三方客户端照官方文档即可接入。
//!
//! 一条连接的流程：
//! 1. TLS 1.3 握手 → WebSocket 升级；升级请求须带 `Authorization: Bearer <key>`，key 不对直接 401。
//! 2. 客户端发 `run-task`（`parameters.feiyin` 带设备代码 / 终端名称）→ 设备绑定校验 → 回 `task-started`。
//! 3. 客户端发二进制音频（16kHz 单声道 PCM i16 LE）→ 转内核；内核结果 → `result-generated`。
//! 4. 客户端发 `finish-task` → 内核出终稿 → `task-finished`。同一连接可再发 `run-task` 开下一段。
//!
//! 防护：同一 IP 连续 5 次鉴权失败锁 10 分钟；握手 10 秒超时；60 秒无任何消息断开；
//! 单条消息 ≤ 1MB；并发连接上限见 `main.rs`。

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::Notify;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;

use crate::asr_shared::control::{Added, Online, Status, TerminalRow};
use crate::asr_shared::now_ts;
use crate::asr_shared::pairing::{pair_uri, AuthError, TerminalStore};
use crate::asr_shared::settings::{ServiceMode, ServiceSettings};
use crate::core_link::CoreLink;
use crate::frame::{EndPayload, Frame, Kind, OpenParams, ResultPayload, MAX_FRAME};
use crate::status;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_FAILS: u32 = 5;
const LOCKOUT: Duration = Duration::from_secs(600);
/// 失败记录表上限（大量不同 IP 乱试时防内存增长）：超出只留锁定中的。
const FAILS_CAP: usize = 4096;

pub struct Shared {
    pub core: CoreLink,
    /// 监听端口、服务模式与证书指纹（控制通道「状态」/「添加终端」用）。
    pub port: u16,
    pub mode: ServiceMode,
    pub fingerprint: String,
    /// 暂停（设计 §16.2：只在内存里，重启恢复运行）：进行中的识别做完；新的 `run-task` 回
    /// `ServicePaused`；新连接握手回 503。
    paused: AtomicBool,
    lockout: Lockout,
    /// 终端表「读-改-写」串行。网关运行期间终端表只由网关写（设置界面经控制通道）。
    store: Mutex<()>,
    /// 已通过终端鉴权的在线连接（连接号 ⇒ 信息）。
    online: Mutex<HashMap<u64, OnlineConn>>,
    next_conn: AtomicU64,
}

struct OnlineConn {
    terminal_id: String,
    net: &'static str,
    login_ts: i64,
    /// 撤销时叫醒该连接让它断开。
    kick: Arc<Notify>,
}

#[derive(Default)]
struct Fails {
    count: u32,
    until: Option<Instant>,
}

/// 按来源 IP 的鉴权失败计数与锁定。
#[derive(Default)]
struct Lockout(Mutex<HashMap<IpAddr, Fails>>);

impl Lockout {
    fn locked(&self, ip: IpAddr, now: Instant) -> bool {
        lock(&self.0)
            .get(&ip)
            .and_then(|f| f.until)
            .is_some_and(|u| now < u)
    }

    /// 记一次失败；本次触发锁定 ⇒ `true`。锁定期满后重新计数。
    fn fail(&self, ip: IpAddr, now: Instant) -> bool {
        let mut map = lock(&self.0);
        if map.len() >= FAILS_CAP {
            map.retain(|_, f| f.until.is_some_and(|u| now < u));
        }
        let f = map.entry(ip).or_default();
        if f.until.is_some_and(|u| now >= u) {
            *f = Fails::default();
        }
        f.count += 1;
        let hit = f.count == MAX_FAILS;
        if hit {
            f.until = Some(now + LOCKOUT);
        }
        hit
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Shared {
    pub fn new(core: CoreLink, port: u16, mode: ServiceMode, fingerprint: String) -> Self {
        Self {
            core,
            port,
            mode,
            fingerprint,
            paused: AtomicBool::new(false),
            lockout: Lockout::default(),
            store: Mutex::default(),
            online: Mutex::default(),
            next_conn: AtomicU64::new(1),
        }
    }

    pub(crate) fn paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn set_paused(&self, p: bool) {
        self.paused.store(p, Ordering::Relaxed);
        log::info!("[asr-gateway] {}", if p { "已暂停" } else { "已继续" });
    }

    /// 在线终端（同一终端多条连接只列一次，取最早登录）。
    pub fn status(&self) -> Status {
        let mut by_id: HashMap<&str, Online> = HashMap::new();
        let map = lock(&self.online);
        for c in map.values() {
            let e = by_id.entry(&c.terminal_id).or_insert_with(|| Online {
                terminal_id: c.terminal_id.clone(),
                net: c.net.to_string(),
                login_ts: c.login_ts,
            });
            if c.login_ts < e.login_ts {
                e.login_ts = c.login_ts;
                e.net = c.net.to_string();
            }
        }
        let mut online: Vec<Online> = by_id.into_values().collect();
        online.sort_by_key(|o| o.login_ts);
        let engine_online = self.core.engine_up();
        let st = self.core.engine_status();
        Status {
            paused: self.paused(),
            mode: self.mode,
            port: self.port,
            fingerprint: self.fingerprint.clone(),
            online,
            engine_online,
            local_realtime_ready: engine_online && st.local_realtime,
            flash_ready: engine_online && st.flash,
            llm_configured: engine_online && st.llm,
            load_error: st.load_error,
            max_sessions: if engine_online
                && match self.mode {
                    ServiceMode::Realtime => st.local_realtime,
                    ServiceMode::Flash => st.flash,
                } {
                st.max_sessions
            } else {
                0
            },
            active_sessions: self.core.active_sessions(),
        }
    }

    /// HTTP 接口终端鉴权（与 WebSocket `authorize` 共用 `TerminalStore::authorize_full`）。
    #[allow(clippy::too_many_arguments)]
    pub fn authorize_http_terminal(
        &self,
        key: &str,
        ip: IpAddr,
        user_id: Option<&str>,
        device_id: &str,
        device_name: &str,
        pair_code: Option<&str>,
        now: i64,
        net: &'static str,
    ) -> Result<(String, String), AuthError> {
        let res = self.with_store(|st| {
            let local_ok = st
                .check_key(key, now)
                .and_then(|t| local_from_loopback(t.local, ip));
            if let Err(e) = local_ok {
                return (Err(e), false);
            }
            match st.authorize_full(key, user_id, device_id, device_name, pair_code, now, true) {
                Ok((id, uid, mut dirty)) => {
                    if let Some(t) = st.get_mut(&id) {
                        t.last_login_ts = now;
                        t.last_net = net.to_string();
                        dirty = true;
                    }
                    (Ok((id, uid)), dirty)
                }
                Err(e) => (Err(e), false),
            }
        });
        if res.is_ok() {
            self.succeed(ip);
        }
        res
    }

    /// FLASH-P2b-01：终端列表（未撤销的；本机终端排最前，其余按添加时间）。
    pub fn terminals(&self) -> Vec<TerminalRow> {
        let online: std::collections::HashSet<String> = lock(&self.online)
            .values()
            .map(|c| c.terminal_id.clone())
            .collect();
        let st = {
            let _g = lock(&self.store);
            TerminalStore::load()
        };
        let mut rows: Vec<TerminalRow> = st
            .terminals
            .iter()
            .filter(|t| !t.revoked)
            .map(|t| {
                let vp_key = t.voiceprint_key();
                TerminalRow {
                    terminal_id: t.id.clone(),
                    user_id: t.user_id.clone(),
                    device_id: t.device_id.clone(),
                    device_name: t.device_name.clone(),
                    bound: t.bound(),
                    local: t.local,
                    created_ts: t.created_ts,
                    last_login_ts: t.last_login_ts,
                    last_logout_ts: t.last_logout_ts,
                    last_net: t.last_net.clone(),
                    online: online.contains(&t.id),
                    has_voiceprint: crate::asr_shared::user_voiceprint_path(vp_key, &t.id)
                        .is_some_and(|p| p.exists()),
                }
            })
            .collect();
        rows.sort_by_key(|r| (!r.local, r.created_ts));
        rows
    }

    /// 找出终端对应的声纹归属键（已绑 `user_id` 则按用户，否则按 `terminal_id`）。
    fn voiceprint_owner_for_terminal(&self, terminal_id: &str) -> String {
        let _g = lock(&self.store);
        TerminalStore::load()
            .get(terminal_id)
            .map(|t| t.voiceprint_key().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| terminal_id.to_string())
    }

    /// FLASH-P2-05 / P2b-01 / USER-DIM：重置某终端所属用户的声纹（终端经 HTTP、管理界面经控制通道，同一做法）。
    /// 引擎在线 ⇒ 交给引擎（它要丢内存那份再删档）；不在线 ⇒ 直接删档（引擎重启后从文件读，自然为空）。
    pub fn reset_voiceprint(&self, terminal_id: &str) {
        let owner_key = self.voiceprint_owner_for_terminal(terminal_id);
        if self.core.engine_up() {
            self.core.send(Frame::new(
                Kind::ResetVoiceprint,
                0,
                owner_key.as_bytes().to_vec(),
            ));
        } else {
            let _ = crate::asr_shared::purge_terminal_voiceprint(&owner_key);
            if owner_key != terminal_id {
                let _ = crate::asr_shared::purge_terminal_voiceprint(terminal_id);
            }
        }
    }

    /// FLASH-P2b-01：让引擎重读 `config.toml`。引擎不在线 ⇒ 不用做（它下次启动本来就读最新的）。
    pub fn reload_config(&self) {
        if self.core.engine_up() {
            self.core
                .send(Frame::new(Kind::ReloadConfig, 0, Vec::new()));
        }
    }

    /// 添加终端：生成 key 与 6 位数字配对码并给出二维码内容（外网地址每次从设置文件现读，设置页改了立即生效）。
    pub fn add_terminal(&self) -> std::io::Result<Added> {
        let now = now_ts();
        let (terminal_id, key, pair_code) = self.with_store_io(|st| {
            st.prune_expired(now);
            st.create_with_pin(now)
        })?;
        let settings = ServiceSettings {
            port: self.port,
            ..ServiceSettings::load()
        };
        let lan = settings.lan_endpoint().unwrap_or_default();
        let wan = settings.wan_endpoint().unwrap_or_default();
        let uri = pair_uri(
            &lan,
            (!wan.is_empty()).then_some(wan.as_str()),
            &key,
            &self.fingerprint,
        );
        Ok(Added {
            terminal_id,
            key,
            pair_code,
            lan,
            wan,
            uri,
        })
    }

    /// FLASH-P2-06：保证有一个可用的本机终端：`existing_key` 仍有效且是本机终端 ⇒ 沿用；否则新建。
    /// 返回 `(终端编号, key 明文)`。
    pub fn ensure_local_terminal(
        &self,
        existing_key: Option<&str>,
    ) -> std::io::Result<(String, String)> {
        let now = now_ts();
        self.with_store_io(|st| {
            if let Some(k) = existing_key {
                if let Ok(t) = st.check_key(k, now) {
                    if t.local {
                        return Ok((t.id.clone(), k.to_string()));
                    }
                }
            }
            st.create_local(now)
        })
    }

    /// 撤销：key 作废 + 该终端所有在线连接断开。返回是否找到该终端。
    /// 若该终端所属用户已无其它有效终端，则同时清理其声纹；若同用户下还有其它终端（如电脑+手机），保留用户声纹。
    pub fn revoke(&self, terminal_id: &str) -> bool {
        let (found, purge_key) = self.with_store(|st| {
            let vp_key = st
                .get(terminal_id)
                .map(|t| t.voiceprint_key().to_string())
                .unwrap_or_default();
            let exists = st.get_mut(terminal_id).is_some();
            let dirty = st.revoke(terminal_id);
            let should_purge =
                if exists && !vp_key.is_empty() && !st.any_active_with_vp_key(&vp_key, terminal_id)
                {
                    Some(vp_key)
                } else {
                    None
                };
            ((exists, should_purge), dirty)
        });
        for c in lock(&self.online).values() {
            if c.terminal_id == terminal_id {
                c.kick.notify_one();
            }
        }
        // FLASH-P0-511：仅当该用户已无其它有效终端时删用户声纹（同用户多终端时保留声纹）。
        if let Some(vp_key) = purge_key {
            if self.core.engine_up() {
                self.core.send(Frame::new(
                    Kind::ResetVoiceprint,
                    0,
                    vp_key.as_bytes().to_vec(),
                ));
            } else if let Err(e) = crate::asr_shared::purge_terminal_voiceprint(&vp_key) {
                log::warn!("[asr-gateway] 删除用户/终端 {vp_key} 的声纹失败：{e}");
            }
        }
        found
    }

    fn locked_out(&self, ip: IpAddr) -> bool {
        self.lockout.locked(ip, Instant::now())
    }

    pub(crate) fn fail(&self, ip: IpAddr) {
        if self.lockout.fail(ip, Instant::now()) {
            log::warn!("[asr-gateway] {ip} 连续鉴权失败，锁定 10 分钟");
        }
    }

    fn succeed(&self, ip: IpAddr) {
        lock(&self.lockout.0).remove(&ip);
    }

    /// 终端表读-改-写。`f` 返回 `(结果, 是否改了)`；改了才落盘。
    fn with_store<R>(&self, f: impl FnOnce(&mut TerminalStore) -> (R, bool)) -> R {
        let _g = lock(&self.store);
        let mut st = TerminalStore::load();
        let (r, dirty) = f(&mut st);
        if dirty {
            if let Err(e) = st.save() {
                log::warn!("[asr-gateway] 保存终端表失败：{e}");
            }
        }
        r
    }

    /// 同上，但修改步骤可能失败（失败不落盘）。
    fn with_store_io<R>(
        &self,
        f: impl FnOnce(&mut TerminalStore) -> std::io::Result<R>,
    ) -> std::io::Result<R> {
        let _g = lock(&self.store);
        let mut st = TerminalStore::load();
        let r = f(&mut st)?;
        st.save()?;
        Ok(r)
    }

    /// 启动时清掉过期未绑定的 key。
    pub fn prune(&self) {
        self.with_store(|st| ((), st.prune_expired(now_ts())));
    }
}

/// 内网 / 外网：来源地址是私网 / 本机 / 链路本地 ⇒ `lan`，否则 `wan`（设计 §8.5）。
pub fn net_kind(ip: IpAddr) -> &'static str {
    let lan = match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            let s0 = v6.segments()[0];
            v6.is_loopback() || (s0 & 0xfe00) == 0xfc00 || (s0 & 0xffc0) == 0xfe80
        }
    };
    if lan {
        "lan"
    } else {
        "wan"
    }
}

/// FLASH-P2-06：本机终端的 key 只接受本机回环来源（泄露了也不能从别处用）。
fn local_from_loopback(local: bool, ip: IpAddr) -> Result<(), AuthError> {
    if local && !ip.is_loopback() {
        return Err(AuthError::InvalidKey);
    }
    Ok(())
}

fn bearer(req: &Request) -> Option<String> {
    let v = req.headers().get("authorization")?.to_str().ok()?.trim();
    let (scheme, key) = v.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| key.trim().to_string())
}

fn reject(status: StatusCode, code: &str) -> ErrorResponse {
    let mut r = ErrorResponse::new(Some(code.to_string()));
    *r.status_mut() = status;
    r
}

pub async fn serve_conn(
    shared: Arc<Shared>,
    acceptor: TlsAcceptor,
    tcp: TcpStream,
    peer: SocketAddr,
) {
    let ip = peer.ip().to_canonical();
    if shared.locked_out(ip) {
        return; // 锁定期内直接断 TCP，连 TLS 都不做（省 CPU）。
    }
    let _ = tcp.set_nodelay(true);
    let mut key = None;
    let tls_and_head = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        let mut tls = acceptor.accept(tcp).await.ok()?;
        let head = status::read_head(&mut tls).await.ok()?;
        Some((tls, head))
    })
    .await;
    let Ok(Some((mut tls, head))) = tls_and_head else {
        return;
    };
    // FLASH-P2-04 / Flash HTTP：命中普通 HTTP 接口 ⇒ 脱离 10s 握手超时，交由 HTTP 处理器执行。
    if let Some(http_head) = status::parse_http_head(&head) {
        answer_api(&shared, ip, &http_head, &mut tls).await;
        return;
    }
    let hs = async {
        let tls = status::Rewind::new(head, tls);
        let cfg = WebSocketConfig::default()
            .max_message_size(Some(MAX_FRAME))
            .max_frame_size(Some(MAX_FRAME));
        let sh = shared.clone();
        let key_out = &mut key;
        tokio_tungstenite::accept_hdr_async_with_config(
            tls,
            |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
                if sh.paused() {
                    // 暂停中不接受新终端接入（§16.2）；不算鉴权失败。
                    return Err(reject(StatusCode::SERVICE_UNAVAILABLE, "ServicePaused"));
                }
                let Some(k) = bearer(req) else {
                    sh.fail(ip);
                    return Err(reject(
                        StatusCode::UNAUTHORIZED,
                        AuthError::InvalidKey.code(),
                    ));
                };
                let checked = {
                    let _g = lock(&sh.store);
                    TerminalStore::load()
                        .check_key(&k, now_ts())
                        .and_then(|t| local_from_loopback(t.local, ip))
                };
                match checked {
                    Ok(()) => {
                        *key_out = Some(k);
                        Ok(resp)
                    }
                    Err(e) => {
                        sh.fail(ip);
                        Err(reject(StatusCode::UNAUTHORIZED, e.code()))
                    }
                }
            },
            Some(cfg),
        )
        .await
        .ok()
    };
    let ws = match tokio::time::timeout(HANDSHAKE_TIMEOUT, hs).await {
        Ok(Some(ws)) => ws,
        _ => return,
    };
    let Some(key) = key else { return };
    let conn_id = shared.next_conn.fetch_add(1, Ordering::Relaxed);
    Conn {
        shared,
        ip,
        key,
        conn_id,
        kick: Arc::new(Notify::new()),
        terminal: None,
        user_id: None,
        device_id: None,
        device_name: None,
        task: None,
    }
    .run(ws)
    .await;
}

struct Task {
    id: String,
    session: u64,
    rx: UnboundedReceiver<Frame>,
}

struct Conn {
    shared: Arc<Shared>,
    ip: IpAddr,
    key: String,
    conn_id: u64,
    kick: Arc<Notify>,
    /// 鉴权通过后的终端内部编号与用户维度信息（首个鉴权报文确定；同一连接后续报文沿用）。
    terminal: Option<String>,
    user_id: Option<String>,
    device_id: Option<String>,
    device_name: Option<String>,
    task: Option<Task>,
}

type Ws =
    tokio_tungstenite::WebSocketStream<status::Rewind<tokio_rustls::server::TlsStream<TcpStream>>>;

/// FLASH-P2-04 / 05 + Flash HTTP：回普通 HTTP 接口。都要带有效终端 key（与识别同一把，失败计入锁定）。
async fn answer_api(
    shared: &Shared,
    ip: IpAddr,
    head: &status::HttpHead,
    tls: &mut tokio_rustls::server::TlsStream<TcpStream>,
) {
    use tokio::io::AsyncWriteExt;
    let Some(key) = head.bearer_key.as_deref() else {
        shared.fail(ip);
        let resp = status::http_response(
            401,
            "Unauthorized",
            &json!({ "error": AuthError::InvalidKey.code() }),
        );
        let _ = tls.write_all(&resp).await;
        let _ = tls.shutdown().await;
        return;
    };
    let resp = match head.api {
        status::Api::Status => {
            let ok = {
                let _g = lock(&shared.store);
                crate::flash_http::check_http_key(&TerminalStore::load(), key, ip, now_ts()).is_ok()
            };
            if ok {
                let st = shared.core.engine_status();
                status::http_response(
                    200,
                    "OK",
                    &status::status_body(
                        shared.mode,
                        shared.core.engine_up(),
                        st.local_realtime,
                        st.flash,
                        st.llm,
                        shared.paused(),
                        st.max_sessions,
                        shared.core.active_sessions(),
                    ),
                )
            } else {
                shared.fail(ip);
                status::http_response(
                    401,
                    "Unauthorized",
                    &json!({ "error": AuthError::InvalidKey.code() }),
                )
            }
        }
        status::Api::VoiceprintReset => {
            if shared.mode == ServiceMode::Flash {
                status::http_response(
                    409,
                    "Conflict",
                    &json!({
                        "error": "ModeMismatch",
                        "message": "voiceprint is disabled in flash mode",
                    }),
                )
            } else {
                let tid = {
                    let _g = lock(&shared.store);
                    crate::flash_http::check_http_key(&TerminalStore::load(), key, ip, now_ts())
                        .ok()
                };
                if let Some(terminal_id) = tid {
                    shared.reset_voiceprint(&terminal_id);
                    status::http_response(200, "OK", &json!({ "reset": true }))
                } else {
                    shared.fail(ip);
                    status::http_response(
                        401,
                        "Unauthorized",
                        &json!({ "error": AuthError::InvalidKey.code() }),
                    )
                }
            }
        }
        status::Api::FlashAsr => {
            crate::flash_http::handle_flash_asr(shared, ip, key, head, tls).await
        }
        status::Api::PairTerminal => {
            crate::flash_http::handle_pair_terminal(shared, ip, key, head, tls).await
        }
        status::Api::GetWordbook => crate::flash_http::handle_get_wordbook(shared, ip, key, head),
        status::Api::UpdateWordbook => {
            crate::flash_http::handle_update_wordbook(shared, ip, key, head, tls).await
        }
    };
    let _ = tls.write_all(&resp).await;
    let _ = tls.shutdown().await;
}

/// 发给客户端的事件（百炼格式：`header.event` + `payload`）。
fn event(task_id: &str, name: &str, payload: Value) -> Message {
    Message::text(
        json!({
            "header": { "task_id": task_id, "event": name, "attributes": {} },
            "payload": payload,
        })
        .to_string(),
    )
}

fn failed(task_id: &str, code: &str, msg: &str) -> Message {
    Message::text(
        json!({
            "header": {
                "task_id": task_id, "event": "task-failed",
                "error_code": code, "error_message": msg, "attributes": {},
            },
            "payload": {},
        })
        .to_string(),
    )
}

/// 内核错误码 ⇒ 对外错误码。
fn end_code(e: &str) -> &'static str {
    match e {
        "not_ready" => "ModelNotReady",
        "mode_mismatch" => "ModeMismatch",
        "capacity" => "ServiceBusy",
        // FLASH-P2-01：引擎崩溃 / 重启时进行中的会话（前台 `core_link`）。
        "engine_restarted" => "EngineRestarted",
        "bad_request" => "InvalidParameter",
        _ => "InternalError",
    }
}

/// FLASH-P0-508：`feiyin.chinese_script`：`"simplified"` / `"traditional"`（大小写不限）；
/// 缺省或认不出 ⇒ `None`（跟服务端本机设置）。
fn chinese_script(v: &Value) -> Option<bool> {
    match v.as_str()?.trim().to_ascii_lowercase().as_str() {
        "simplified" => Some(false),
        "traditional" => Some(true),
        _ => None,
    }
}

/// `vocabulary` 两种写法都收：百炼的 `{词: 权重}` 对象，或字符串数组。
fn vocabulary(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Object(m)) => m.keys().cloned().collect(),
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

async fn next_core(task: &mut Option<Task>) -> Option<Frame> {
    match task {
        Some(t) => t.rx.recv().await,
        None => std::future::pending().await,
    }
}

impl Conn {
    async fn run(mut self, mut ws: Ws) {
        let kick = self.kick.clone();
        let mut deadline = tokio::time::Instant::now() + IDLE_TIMEOUT;
        loop {
            let ok = tokio::select! {
                msg = ws.next() => match msg {
                    Some(Ok(m)) => {
                        deadline = tokio::time::Instant::now() + IDLE_TIMEOUT;
                        self.on_client(&mut ws, m).await
                    }
                    _ => false,
                },
                f = next_core(&mut self.task) => match f {
                    Some(f) => self.on_core(&mut ws, f).await,
                    None => false, // 路由没了（内核那边出问题）
                },
                // 撤销配对：立即断开（进行中的识别一并取消）。
                _ = kick.notified() => {
                    if let Some(t) = &self.task {
                        let _ = ws.send(failed(&t.id, AuthError::Revoked.code(), "terminal revoked")).await;
                    }
                    false
                }
                _ = tokio::time::sleep_until(deadline) => false,
            };
            if !ok {
                break;
            }
        }
        self.cancel_task();
        let _ = ws.close(None).await;
        lock(&self.shared.online).remove(&self.conn_id);
        if let Some(id) = &self.terminal {
            self.shared.core.logout(self.conn_id);
            self.shared.with_store(|st| match st.get_mut(id) {
                Some(t) => {
                    t.last_logout_ts = now_ts();
                    ((), true)
                }
                None => ((), false),
            });
        }
    }

    fn cancel_task(&mut self) {
        if let Some(t) = self.task.take() {
            self.shared
                .core
                .send(Frame::new(Kind::Cancel, t.session, Vec::new()));
            self.shared.core.close(t.session);
        }
    }

    async fn on_client(&mut self, ws: &mut Ws, m: Message) -> bool {
        match m {
            Message::Binary(b) => {
                if let Some(t) = &self.task {
                    self.shared
                        .core
                        .send(Frame::new(Kind::Audio, t.session, b.to_vec()));
                }
                true
            }
            Message::Text(s) => {
                let Ok(v) = serde_json::from_str::<Value>(s.as_str()) else {
                    return ws
                        .send(failed("", "InvalidParameter", "bad json"))
                        .await
                        .is_ok();
                };
                let header = &v["header"];
                let task_id = header["task_id"].as_str().unwrap_or_default().to_string();
                match header["action"].as_str() {
                    Some("pair-terminal") => self.pair_terminal(ws, task_id, &v["payload"]).await,
                    Some("get-wordbook") => self.get_wordbook(ws, task_id, &v["payload"]).await,
                    Some("update-wordbook") => {
                        self.update_wordbook(ws, task_id, &v["payload"]).await
                    }
                    Some("run-task") => self.run_task(ws, task_id, &v["payload"]).await,
                    Some("finish-task") => {
                        // FLASH-P3-B：`finish-task` 可带 `parameters.translation_enabled`（说完时定的翻译开关，
                        // 覆盖 `run-task` 的值；翻译热键可以在录音中途按下）。不带 ⇒ 沿用开始时的。
                        let translate = v["payload"]["parameters"]["translation_enabled"].as_bool();
                        match &self.task {
                            Some(t) if t.id == task_id => self.shared.core.send(Frame::new(
                                Kind::Finish,
                                t.session,
                                crate::frame::finish_body(translate),
                            )),
                            _ => {
                                return ws
                                    .send(failed(&task_id, "InvalidParameter", "no such task"))
                                    .await
                                    .is_ok()
                            }
                        }
                        true
                    }
                    _ => ws
                        .send(failed(&task_id, "InvalidParameter", "unknown action"))
                        .await
                        .is_ok(),
                }
            }
            Message::Close(_) => false,
            _ => true, // Ping / Pong 由 tungstenite 自动处理
        }
    }

    /// 从 `payload.parameters.feiyin` 或 `payload.feiyin` 提取身份与配对码；若本连接已鉴权且报文中省略，则沿用连接缓存。
    fn extract_identity<'a>(&self, payload: &'a Value) -> (String, String, String, Option<String>) {
        let fy = if payload["parameters"]["feiyin"].is_object() {
            &payload["parameters"]["feiyin"]
        } else {
            &payload["feiyin"]
        };
        let uid = fy["user_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.user_id.clone())
            .unwrap_or_default();
        let did = fy["device_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.device_id.clone())
            .unwrap_or_default();
        let dname = fy["device_name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.device_name.clone())
            .unwrap_or_default();
        let pin = fy["pair_code"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        (uid, did, dname, pin)
    }

    /// WebSocket Action：`pair-terminal` — 配对阶段立即验证 6 位数字配对码并绑定用户 ID 与设备码。
    async fn pair_terminal(&mut self, ws: &mut Ws, task_id: String, payload: &Value) -> bool {
        let fail = |code: &str, msg: &str| failed(&task_id, code, msg);
        if task_id.is_empty() {
            return ws
                .send(fail("InvalidParameter", "missing task_id"))
                .await
                .is_ok();
        }
        let (user_id, device_id, device_name, pair_code) = self.extract_identity(payload);
        let (terminal, effective_uid) = match self.authorize(
            (!user_id.is_empty()).then_some(user_id.as_str()),
            &device_id,
            &device_name,
            pair_code.as_deref(),
        ) {
            Ok(v) => v,
            Err(e) => {
                let _ = ws.send(fail(e.code(), "terminal not authorized")).await;
                return false;
            }
        };
        ws.send(event(
            &task_id,
            "terminal-paired",
            json!({
                "terminal_id": terminal,
                "user_id": effective_uid,
                "device_id": device_id,
                "device_name": device_name,
            }),
        ))
        .await
        .is_ok()
    }

    /// WebSocket Action：`get-wordbook` — 查询当前用户的最新词库（含用户词条与系统词条）。
    async fn get_wordbook(&mut self, ws: &mut Ws, task_id: String, payload: &Value) -> bool {
        let fail = |code: &str, msg: &str| failed(&task_id, code, msg);
        if task_id.is_empty() {
            return ws
                .send(fail("InvalidParameter", "missing task_id"))
                .await
                .is_ok();
        }
        let (user_id, device_id, device_name, pair_code) = self.extract_identity(payload);
        let (_, effective_uid) = match self.authorize(
            (!user_id.is_empty()).then_some(user_id.as_str()),
            &device_id,
            &device_name,
            pair_code.as_deref(),
        ) {
            Ok(v) => v,
            Err(e) => {
                let _ = ws.send(fail(e.code(), "terminal not authorized")).await;
                return false;
            }
        };
        match crate::wordbook::db::get_user_wordbook(&effective_uid) {
            Ok(wb) => ws
                .send(event(
                    &task_id,
                    "wordbook-result",
                    json!({
                        "user_id": wb.user_id,
                        "user_count": wb.user_words.len(),
                        "system_count": wb.system_words.len(),
                        "user_words": wb.user_words,
                        "system_words": wb.system_words,
                        "entries": wb.entries,
                    }),
                ))
                .await
                .is_ok(),
            Err(e) => {
                log::warn!("[asr-gateway] get-wordbook failed for user {effective_uid}: {e}");
                ws.send(fail("InternalError", "failed to load wordbook"))
                    .await
                    .is_ok()
            }
        }
    }

    /// WebSocket Action：`update-wordbook` — 全量更新当前用户的用户词条（不支持客户端更新系统词条）。
    async fn update_wordbook(&mut self, ws: &mut Ws, task_id: String, payload: &Value) -> bool {
        let fail = |code: &str, msg: &str| failed(&task_id, code, msg);
        if task_id.is_empty() {
            return ws
                .send(fail("InvalidParameter", "missing task_id"))
                .await
                .is_ok();
        }
        if payload.get("system_words").is_some() {
            return ws
                .send(fail(
                    "InvalidParameter",
                    "system wordbook cannot be updated by client",
                ))
                .await
                .is_ok();
        }
        let words_val = payload.get("user_words").or_else(|| payload.get("words"));
        let Some(words_arr) = words_val.and_then(|v| v.as_array()) else {
            return ws
                .send(fail("InvalidParameter", "missing user_words array"))
                .await
                .is_ok();
        };
        let words: Vec<String> = words_arr
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();

        let (user_id, device_id, device_name, pair_code) = self.extract_identity(payload);
        let (_, effective_uid) = match self.authorize(
            (!user_id.is_empty()).then_some(user_id.as_str()),
            &device_id,
            &device_name,
            pair_code.as_deref(),
        ) {
            Ok(v) => v,
            Err(e) => {
                let _ = ws.send(fail(e.code(), "terminal not authorized")).await;
                return false;
            }
        };
        match crate::wordbook::db::replace_user_words(&effective_uid, &words) {
            Ok(wb) => ws
                .send(event(
                    &task_id,
                    "wordbook-updated",
                    json!({
                        "user_id": wb.user_id,
                        "user_count": wb.user_words.len(),
                        "system_count": wb.system_words.len(),
                        "user_words": wb.user_words,
                        "system_words": wb.system_words,
                    }),
                ))
                .await
                .is_ok(),
            Err(e) => {
                log::warn!("[asr-gateway] update-wordbook failed for user {effective_uid}: {e}");
                ws.send(fail("InternalError", "failed to update wordbook"))
                    .await
                    .is_ok()
            }
        }
    }

    async fn run_task(&mut self, ws: &mut Ws, task_id: String, payload: &Value) -> bool {
        if self.shared.mode != ServiceMode::Realtime {
            return ws
                .send(failed(
                    &task_id,
                    "ModeMismatch",
                    "service is running in flash mode; use POST /v1/asr/flash",
                ))
                .await
                .is_ok();
        }
        let fail = |code: &str, msg: &str| failed(&task_id, code, msg);
        if task_id.is_empty() {
            return ws
                .send(fail("InvalidParameter", "missing task_id"))
                .await
                .is_ok();
        }
        if self.task.is_some() {
            return ws
                .send(fail("InvalidParameter", "a task is already running"))
                .await
                .is_ok();
        }
        if self.shared.paused() {
            return ws
                .send(fail("ServicePaused", "service paused"))
                .await
                .is_ok();
        }
        let p = &payload["parameters"];
        let format = p["format"].as_str().unwrap_or("pcm");
        let rate = p["sample_rate"].as_u64().unwrap_or(16000);
        if !format.eq_ignore_ascii_case("pcm") || rate != 16000 {
            return ws
                .send(fail(
                    "UnsupportedFormat",
                    "only pcm 16000Hz mono 16-bit is supported",
                ))
                .await
                .is_ok();
        }
        let (user_id, device_id, device_name, pair_code) = self.extract_identity(payload);
        let (terminal, effective_uid) = match self.authorize(
            (!user_id.is_empty()).then_some(user_id.as_str()),
            &device_id,
            &device_name,
            pair_code.as_deref(),
        ) {
            Ok(v) => v,
            Err(e) => {
                let _ = ws.send(fail(e.code(), "terminal not authorized")).await;
                return false; // 鉴权失败断开
            }
        };
        let params = OpenParams {
            user_id: effective_uid,
            device_id,
            device_name,
            terminal_id: terminal,
            vocabulary: vocabulary(p.get("vocabulary")),
            // S10：终端可控的三项（阿里同名字段；缺省 = 数字规整开、补标点开、不翻译）。
            itn: p["inverse_text_normalization_enabled"]
                .as_bool()
                .unwrap_or(true),
            punctuation: p["punctuation_prediction_enabled"]
                .as_bool()
                .unwrap_or(true),
            translate: p["translation_enabled"].as_bool().unwrap_or(false),
            // FLASH-P0-508 / 510：飞音自加的三项放 `parameters.feiyin`（阿里同名的才放顶层）。
            strip_trailing: p["feiyin"]["strip_trailing_punct"]
                .as_bool()
                .unwrap_or(false),
            traditional: chinese_script(&p["feiyin"]["chinese_script"]),
            optimize: p["feiyin"]["output_optimization_enabled"]
                .as_bool()
                .unwrap_or(false),
            // FLASH-P2-05：场景（给输出优化）；不是对象 / 解析失败 ⇒ 场景未知。
            scene: p["feiyin"]["scene"]
                .is_object()
                .then(|| serde_json::from_value(p["feiyin"]["scene"].clone()).ok())
                .flatten(),
            // 终稿要不要精确逐字时间；缺省要（第三方字幕等用途），飞音输入法传 false 换松键更快出终稿。
            word_times: p["feiyin"]["word_times"].as_bool().unwrap_or(true),
            // 增强结巴 / 口水 / 重复词优化；缺省 false（回落现有保守规则）。
            enhanced_disfluency: p["feiyin"]["enhanced_disfluency"]
                .as_bool()
                .unwrap_or(false),
            flash: false,
            language: String::new(),
            context: String::new(),
        };
        let (session, rx) = self.shared.core.open(&params);
        self.task = Some(Task {
            id: task_id.clone(),
            session,
            rx,
        });
        ws.send(event(&task_id, "task-started", json!({})))
            .await
            .is_ok()
    }

    /// 首个鉴权报文：key + 6 位数字配对码（首次绑定时）+ user_id + 设备代码校验（未绑定则绑定）并记登录；之后沿用。
    fn authorize(
        &mut self,
        user_id: Option<&str>,
        device_id: &str,
        device_name: &str,
        pair_code: Option<&str>,
    ) -> Result<(String, String), AuthError> {
        let now = now_ts();
        let net = net_kind(self.ip);
        let first = self.terminal.is_none();
        let shared = &self.shared;
        let (conn_id, kick) = (self.conn_id, &self.kick);
        let r = shared.with_store(|st| {
            match st.authorize_full(
                &self.key,
                user_id,
                device_id,
                device_name,
                pair_code,
                now,
                true,
            ) {
                Ok((id, uid, mut dirty)) => {
                    if first {
                        if let Some(t) = st.get_mut(&id) {
                            t.last_login_ts = now;
                            t.last_net = net.to_string();
                            dirty = true;
                        }
                        // 在终端表锁内登记在线：与「撤销」互斥，不会出现撤销后才登记、踢不掉的连接。
                        lock(&shared.online).insert(
                            conn_id,
                            OnlineConn {
                                terminal_id: id.clone(),
                                net,
                                login_ts: now,
                                kick: kick.clone(),
                            },
                        );
                    }
                    (Ok((id, uid)), dirty)
                }
                Err(e) => (Err(e), false),
            }
        });
        match &r {
            Ok((id, uid)) => {
                if self.terminal.as_ref().is_some_and(|t| t != id) {
                    return Err(AuthError::DeviceMismatch);
                }
                if self.user_id.as_ref().is_some_and(|u| u != uid) {
                    return Err(AuthError::UserMismatch);
                }
                self.shared.succeed(self.ip);
                if first {
                    // 统计「登录 / 退出」记录由内核写（§16.4）；前台记下在线连接，引擎重启后补报。
                    self.shared.core.login(self.conn_id, id);
                }
                self.terminal = Some(id.clone());
                self.user_id = Some(uid.clone());
                self.device_id = Some(device_id.trim().to_string());
                self.device_name = Some(device_name.trim().to_string());
            }
            Err(_) => self.shared.fail(self.ip),
        }
        r
    }

    async fn on_core(&mut self, ws: &mut Ws, f: Frame) -> bool {
        let Some(task_id) = self.task.as_ref().map(|t| t.id.clone()) else {
            return true;
        };
        match f.kind {
            Kind::Result => {
                let Ok(r) = serde_json::from_slice::<ResultPayload>(&f.body) else {
                    return true;
                };
                ws.send(event(&task_id, "result-generated", result_json(&r)))
                    .await
                    .is_ok()
            }
            Kind::End => {
                self.shared.core.close(f.session);
                self.task = None;
                let end: EndPayload = serde_json::from_slice(&f.body).unwrap_or_default();
                let msg = if end.error.is_empty() {
                    event(
                        &task_id,
                        "task-finished",
                        // FLASH-P2-05：`speech_ms` = 有效语音毫秒（终端记使用统计）。
                        json!({ "output": {}, "usage": {
                            "duration": end.audio_secs.ceil() as u64,
                            "speech_ms": end.speech_ms,
                        } }),
                    )
                } else {
                    failed(&task_id, end_code(&end.error), &end.error)
                };
                ws.send(msg).await.is_ok()
            }
            _ => true,
        }
    }
}

/// `result-generated` 的 `payload`。一期整段一句（sentence_id 恒 1，text 为全文）；扩展字段按设计 §5.1
/// 放 `output.feiyin`。S9：`words` 按阿里格式（毫秒，相对本会话第一帧音频），句子起止取首末词；
/// 各词时间来源按序放 `feiyin.ts_source`（与 `words` 一一对应）。
fn result_json(r: &ResultPayload) -> Value {
    let words: Vec<Value> = r
        .words
        .iter()
        .map(|w| {
            json!({
                "begin_time": w.begin_time,
                "end_time": w.end_time,
                "text": w.text,
                "punctuation": w.punctuation,
            })
        })
        .collect();
    let sources: Vec<&str> = r.words.iter().map(|w| w.source.as_str()).collect();
    let mut v = json!({
        "output": {
            "sentence": {
                "sentence_id": 1,
                "begin_time": r.words.first().map_or(0, |w| w.begin_time),
                "end_time": r.words.last().map(|w| w.end_time),
                "text": r.text,
                "sentence_end": r.is_final,
                "words": words,
            },
            "feiyin": { "tentative": r.tentative, "ts_source": sources },
        },
        "usage": null,
    });
    // FLASH-P2-05：终稿附带（空 ⇒ 不出现该键）。
    if !r.wordbook_hits.is_empty() {
        v["output"]["feiyin"]["wordbook_hits"] = json!(r.wordbook_hits);
    }
    if !r.learn_suggestions.is_empty() {
        v["output"]["feiyin"]["learn_suggestions"] = json!(r.learn_suggestions);
    }
    if !r.optimization_skipped.is_empty() {
        v["output"]["feiyin"]["optimization_skipped"] = json!(r.optimization_skipped);
    }
    // S10：终稿译文（阿里 Gummy 同形 `output.translations[]`）；没有译文 ⇒ 不出现该键。
    if let Some(t) = &r.translation {
        v["output"]["translations"] = json!([{
            "sentence_id": 1,
            "lang": t.lang,
            "text": t.text,
            "sentence_end": true,
        }]);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_wan_classification() {
        for (ip, want) in [
            ("192.168.1.5", "lan"),
            ("10.0.0.1", "lan"),
            ("172.16.3.4", "lan"),
            ("127.0.0.1", "lan"),
            ("169.254.1.1", "lan"),
            ("8.8.8.8", "wan"),
            ("::1", "lan"),
            ("fd00::1", "lan"),
            ("fe80::1", "lan"),
            ("::ffff:192.168.1.5", "lan"),
            ("2001:db8::1", "wan"),
        ] {
            assert_eq!(net_kind(ip.parse().unwrap()), want, "{ip}");
        }
    }

    #[test]
    fn vocabulary_shapes() {
        assert_eq!(vocabulary(Some(&json!({"飞音": 5}))), vec!["飞音"]);
        assert_eq!(vocabulary(Some(&json!(["a", 1, "b"]))), vec!["a", "b"]);
        assert!(vocabulary(None).is_empty());
    }

    #[test]
    fn lockout_after_five_failures() {
        let lo = Lockout::default();
        let ip: IpAddr = "1.2.3.4".parse().unwrap();
        let other: IpAddr = "5.6.7.8".parse().unwrap();
        let t0 = Instant::now();
        for i in 1..MAX_FAILS {
            assert!(!lo.fail(ip, t0), "第 {i} 次不锁");
            assert!(!lo.locked(ip, t0));
        }
        assert!(lo.fail(ip, t0), "第 5 次锁定");
        assert!(lo.locked(ip, t0 + Duration::from_secs(599)));
        assert!(!lo.locked(other, t0), "只锁该 IP");
        let after = t0 + LOCKOUT;
        assert!(!lo.locked(ip, after), "10 分钟后解锁");
        assert!(!lo.fail(ip, after), "解锁后重新计数");
    }

    fn word(b: i64, e: i64, t: &str, p: &str, s: &str) -> crate::frame::ResultWord {
        crate::frame::ResultWord {
            begin_time: b,
            end_time: e,
            text: t.into(),
            punctuation: p.into(),
            source: s.into(),
        }
    }

    /// S9：带逐词时间 ⇒ `sentence.words[i]` 字段齐全、句子起止取首末词、来源按序放 `feiyin.ts_source`。
    #[test]
    fn s9_result_json_with_words() {
        let r = ResultPayload {
            translation: None,
            is_final: true,
            text: "你好，hello".into(),
            tentative: 0,
            words: vec![
                word(120, 300, "你", "", "aligned"),
                word(300, 520, "好", "，", "rough"),
                word(600, 900, "hello", "", "estimated"),
            ],
            ..Default::default()
        };
        let v = result_json(&r);
        let s = &v["output"]["sentence"];
        assert_eq!(s["begin_time"], 120, "句子起点 = 首词 begin");
        assert_eq!(s["end_time"], 900, "句子终点 = 末词 end");
        assert_eq!(s["text"], "你好，hello");
        assert_eq!(s["sentence_end"], true);
        let words = s["words"].as_array().expect("words 是数组");
        assert_eq!(words.len(), 3);
        assert_eq!(words[1]["begin_time"], 300);
        assert_eq!(words[1]["end_time"], 520);
        assert_eq!(words[1]["text"], "好");
        assert_eq!(words[1]["punctuation"], "，");
        assert_eq!(words[2]["text"], "hello");
        assert_eq!(
            v["output"]["feiyin"]["ts_source"],
            json!(["aligned", "rough", "estimated"]),
            "来源与 words 一一对应、保持顺序"
        );
        assert_eq!(v["output"]["feiyin"]["tentative"], 0);
        // 词表拼回原文（电脑客户端逐字对齐的前提）。
        let joined: String = words
            .iter()
            .map(|w| {
                format!(
                    "{}{}",
                    w["text"].as_str().unwrap(),
                    w["punctuation"].as_str().unwrap()
                )
            })
            .collect();
        assert_eq!(joined, "你好，hello");
    }

    /// S9：无词（空文本 / 老内核）⇒ `words` 空数组、`begin_time` 0、`end_time` null、`ts_source` 空数组。
    #[test]
    fn s9_result_json_without_words() {
        let r = ResultPayload {
            translation: None,
            is_final: false,
            text: "你好".into(),
            tentative: 2,
            words: Vec::new(),
            ..Default::default()
        };
        let v = result_json(&r);
        let s = &v["output"]["sentence"];
        assert_eq!(s["words"], json!([]));
        assert_eq!(s["begin_time"], 0);
        assert!(s["end_time"].is_null());
        assert_eq!(s["sentence_end"], false);
        assert_eq!(v["output"]["feiyin"]["ts_source"], json!([]));
        assert_eq!(v["output"]["feiyin"]["tentative"], 2);
        assert!(v["usage"].is_null());
        assert!(v["output"].get("translations").is_none());
    }

    /// S10：终稿带译文 ⇒ `output.translations[0]` 四个字段齐全（阿里 Gummy 同形）。
    #[test]
    fn s10_result_json_with_translation() {
        let r = ResultPayload {
            translation: Some(crate::frame::TranslationPayload {
                lang: "en".into(),
                text: "Hello, world.".into(),
            }),
            is_final: true,
            text: "你好，世界。".into(),
            tentative: 0,
            words: Vec::new(),
            ..Default::default()
        };
        let v = result_json(&r);
        let ts = v["output"]["translations"]
            .as_array()
            .expect("translations 是数组");
        assert_eq!(ts.len(), 1);
        assert_eq!(ts[0]["sentence_id"], 1);
        assert_eq!(ts[0]["lang"], "en");
        assert_eq!(ts[0]["text"], "Hello, world.");
        assert_eq!(ts[0]["sentence_end"], true);
        // 原文字段不受影响。
        assert_eq!(v["output"]["sentence"]["text"], "你好，世界。");
    }

    /// S10：没有译文 ⇒ 键不出现（不是 null / 空数组）。
    #[test]
    fn s10_result_json_without_translation_has_no_key() {
        let r = ResultPayload {
            translation: None,
            is_final: true,
            text: "你好".into(),
            tentative: 0,
            words: Vec::new(),
            ..Default::default()
        };
        let v = result_json(&r);
        assert!(v["output"].get("translations").is_none(), "{v}");
    }

    // ─── TEST-SYNC-491 / S10 护栏 6-7 ──────────────────────────────────────

    /// 取 ws.rs 生产区（`#[cfg(test)]` 之前）——网关是独立 binary，没有 crate::guard_prod_lines。
    fn prod_src() -> &'static str {
        let src = include_str!("ws.rs");
        let at = src
            .find("#[cfg(test)]")
            .expect("ws.rs 应有 #[cfg(test)] 测试模块");
        &src[..at]
    }

    /// S10 护栏 6（源码）：OpenParams 三项参数解析内联在 `run_task`，顺序固定、默认值：
    /// ITN 默认 `true`、补标点默认 `true`、翻译默认 `false`。无独立函数（内联三项）。
    #[test]
    fn s10_param_parsing_defaults() {
        let prod = prod_src();
        // 去掉全部空白，把跨行链式调用压成一行再匹配。
        let compact: String = prod.chars().filter(|c| !c.is_whitespace()).collect();

        // 三项依次出现，各自默认值正确（锚点拆开防自匹配）。
        let itn_key = concat!("p[\"", "inverse_text_normalization_enabled", "\"]");
        let itn_default = concat!(
            "p[\"",
            "inverse_text_normalization_enabled",
            "\"].as_bool().unwrap_or(true)"
        );
        let punct_key = concat!("p[\"", "punctuation_prediction_enabled", "\"]");
        let punct_default = concat!(
            "p[\"",
            "punctuation_prediction_enabled",
            "\"].as_bool().unwrap_or(true)"
        );
        let trans_key = concat!("p[\"", "translation_enabled", "\"]");
        let trans_default = concat!(
            "p[\"",
            "translation_enabled",
            "\"].as_bool().unwrap_or(false)"
        );

        assert!(compact.contains(itn_key), "生产区应解析 {itn_key}");
        assert!(compact.contains(itn_default), "{itn_default} 应出现");
        assert!(compact.contains(punct_key), "生产区应解析 {punct_key}");
        assert!(compact.contains(punct_default), "{punct_default} 应出现");
        assert!(compact.contains(trans_key), "生产区应解析 {trans_key}");
        assert!(compact.contains(trans_default), "{trans_default} 应出现");

        // 顺序：ITN → 标点 → 翻译。
        let i_itn = compact.find(itn_default).expect("itn_default 位置");
        let i_punct = compact.find(punct_default).expect("punct_default 位置");
        let i_trans = compact.find(trans_default).expect("trans_default 位置");
        assert!(
            i_itn < i_punct && i_punct < i_trans,
            "三项解析顺序应为 ITN → 标点 → 翻译"
        );
    }

    /// S10 护栏 7：`result_json` 行为。
    /// (a) 预览（is_final=false）即使 translation 为 Some 也照实输出（网关不做过滤，过滤在内核）；
    /// (b) words 为空 ⇒ sentence.end_time 为 null、begin_time 为 0。
    #[test]
    fn s10_result_json_preview_with_translation_still_outputs() {
        use crate::frame::TranslationPayload;

        // (a) is_final=false + 有译文 ⇒ translations 键照实出现，sentence_end=false。
        let r = ResultPayload {
            translation: Some(TranslationPayload {
                lang: "en".into(),
                text: "Hello".into(),
            }),
            is_final: false,
            text: "你好".into(),
            tentative: 2,
            words: Vec::new(),
            ..Default::default()
        };
        let v = result_json(&r);
        assert!(
            v["output"].get("translations").is_some(),
            "预览帧即使 is_final=false 也应输出 translations（网关不过滤）: {v}"
        );
        assert_eq!(v["output"]["sentence"]["sentence_end"], false);
        assert_eq!(v["output"]["translations"][0]["text"], "Hello");

        // (b) words 为空 ⇒ begin_time=0、end_time=null。
        let r2 = ResultPayload {
            translation: None,
            is_final: true,
            text: String::new(),
            tentative: 0,
            words: Vec::new(),
            ..Default::default()
        };
        let v2 = result_json(&r2);
        assert_eq!(v2["output"]["sentence"]["begin_time"], 0, "{v2}");
        assert!(
            v2["output"]["sentence"]["end_time"].is_null(),
            "words 为空时 end_time 应为 null: {v2}"
        );
    }

    /// FLASH-P0-508：`feiyin.chinese_script` 解析（大小写 / 空白不限；认不出 ⇒ 跟服务端设置）。
    #[test]
    fn chinese_script_param() {
        assert_eq!(chinese_script(&json!("simplified")), Some(false));
        assert_eq!(chinese_script(&json!(" Traditional ")), Some(true));
        assert_eq!(chinese_script(&json!("klingon")), None);
        assert_eq!(chinese_script(&json!(1)), None);
        assert_eq!(chinese_script(&Value::Null), None);
    }

    /// FLASH-P0-508 / 510（源码）：飞音自加的三项从 `parameters.feiyin` 取、缺省全关 / 跟服务端；
    /// 阿里同名三项仍在顶层（老终端不改也能用）。
    #[test]
    fn flash_p0_feiyin_params_parsed_from_feiyin_object() {
        let compact: String = prod_src().chars().filter(|c| !c.is_whitespace()).collect();
        for needle in [
            r#"strip_trailing:p["feiyin"]["strip_trailing_punct"].as_bool().unwrap_or(false)"#,
            r#"traditional:chinese_script(&p["feiyin"]["chinese_script"])"#,
            r#"optimize:p["feiyin"]["output_optimization_enabled"].as_bool().unwrap_or(false)"#,
            r#"translate:p["translation_enabled"].as_bool().unwrap_or(false)"#,
            r#"word_times:p["feiyin"]["word_times"].as_bool().unwrap_or(true)"#,
            r#"enhanced_disfluency:p["feiyin"]["enhanced_disfluency"].as_bool().unwrap_or(false)"#,
        ] {
            assert!(compact.contains(needle), "缺少：{needle}");
        }
    }

    /// FLASH-P0-511 / USER-DIM（源码）：网关吊销终端时仅在该用户已无其它有效终端时删用户声纹。
    #[test]
    fn revoke_purges_terminal_voiceprint() {
        let prod = prod_src();
        let body = prod
            .split("pub fn revoke(&self, terminal_id: &str) -> bool {")
            .nth(1)
            .expect("revoke 锚点");
        let body = &body[..body
            .find(
                "
    }
",
            )
            .expect("函数尾")];
        assert!(
            body.contains("any_active_with_vp_key") && body.contains("purge_terminal_voiceprint"),
            "{body}"
        );
    }

    /// FLASH-P2-05：终稿附带字段进 `output.feiyin`；空 ⇒ 不出现该键。
    #[test]
    fn final_extras_in_result_json() {
        let r = ResultPayload {
            is_final: true,
            text: "飞音".into(),
            wordbook_hits: vec!["飞音".into()],
            learn_suggestions: vec!["八方思见说".into()],
            optimization_skipped: "llm_not_configured".into(),
            ..Default::default()
        };
        let v = result_json(&r);
        assert_eq!(v["output"]["feiyin"]["wordbook_hits"], json!(["飞音"]));
        assert_eq!(
            v["output"]["feiyin"]["learn_suggestions"],
            json!(["八方思见说"])
        );
        assert_eq!(
            v["output"]["feiyin"]["optimization_skipped"],
            "llm_not_configured"
        );
        let v = result_json(&ResultPayload::default());
        for k in ["wordbook_hits", "learn_suggestions", "optimization_skipped"] {
            assert!(v["output"]["feiyin"].get(k).is_none(), "{k}");
        }
    }
}
