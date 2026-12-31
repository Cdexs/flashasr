//! FLASH-P2b-03：服务页 + 终端页后端（由 voice-ime 设置界面「识别服务」页 `src-tauri/src/asr_server.rs` 改来）。
//!
//! - 启动 / 停止 = 写 `asr-service.json` 的总开关（前台 1 秒内跟上：自重启）。
//! - 暂停 / 添加终端 / 撤销 / 重置声纹 / 终端列表：前台在运行 ⇒ 经本机控制通道（运行期间终端表只由前台写）；
//!   前台没在运行 ⇒ 撤销 / 重置声纹直接改文件（此时没有别的写者），添加终端要求服务在运行（连接码要带证书指纹）。
//! - 用量数字：只读 `usage-stats.sqlite`（引擎写）。
//! - 错误一律回错误码，界面按码取文案（不把内部错误原文上屏）。

use serde::Serialize;

use crate::asr_shared::control::{self, Added, Request, Status, TerminalRow as CtlRow};
use crate::asr_shared::pairing::{self, TerminalStore};
use crate::asr_shared::settings::ServiceSettings;
use crate::asr_shared::{self, purge_terminal_voiceprint};
use crate::usage_stats as stats;

const ERR_NOT_RUNNING: &str = "not_running";
const ERR_IO: &str = "io";
const ERR_NOT_FOUND: &str = "not_found";

#[derive(Serialize)]
pub struct TerminalRow {
    pub id: String,
    pub user_id: String,
    pub device_id: String,
    pub device_name: String,
    pub local: bool,
    pub bound: bool,
    pub created_ts: i64,
    pub last_login_ts: i64,
    pub last_logout_ts: i64,
    /// `lan` / `wan`：在线取当前连接，离线取最近一次。
    pub net: String,
    pub online: bool,
    pub has_voiceprint: bool,
    pub week_speech_ms: u64,
    pub week_words: u64,
    pub total_speech_ms: u64,
    pub total_words: u64,
}

#[derive(Serialize)]
pub struct Overview {
    pub enabled: bool,
    pub mode: String,
    pub port: u16,
    pub wan_host: String,
    pub wan_port: u16,
    /// 前台在运行（控制通道连得上）。
    pub running: bool,
    pub paused: bool,
    pub engine_online: bool,
    pub local_realtime_ready: bool,
    pub llm_configured: bool,
    /// 本地实时模型加载失败的原因（引擎原文，界面放在「详情」里给排查用；空 = 没失败）。
    pub load_error: String,
    /// 模型目录（界面显示路径 + 「打开文件夹」）。
    pub model_dir: String,
    /// MODELS-PACK：缺文件的模型文件夹（空 = 模型都在）。非空 ⇒ 界面显示下载与放置步骤。
    pub missing_models: Vec<String>,
    /// MODELS-PACK：模型包下载页（`asr_shared::models::MODELS_DOWNLOAD_URL`，界面显示与复制都用这一份）。
    pub models_download_url: String,
    /// MODELS-PACK：模型包解压到哪里（程序文件夹；包里自带 `models\` 一层）。
    pub app_dir: String,
    /// 内网 `地址:端口`（自动）。
    pub lan: String,
    pub fingerprint: String,
    pub online_count: usize,
    pub paired_count: usize,
    pub terminals: Vec<TerminalRow>,
}

fn status() -> Option<Status> {
    control::call(&Request::Status).ok().and_then(|r| r.status)
}

/// 前台在运行 ⇒ 控制通道给的列表（带在线状态）；否则直接读终端表（全部离线）。
/// 从没连过的普通 key（添加了还没去连）不进列表：过期即清，未过期只是在等扫码。本机终端总是列出。
fn terminal_rows(running: bool) -> Vec<CtlRow> {
    let from_ctl = running
        .then(|| control::call(&Request::Terminals).ok())
        .flatten()
        .and_then(|r| r.terminals);
    let rows = from_ctl.unwrap_or_else(|| {
        TerminalStore::load()
            .terminals
            .iter()
            .filter(|t| !t.revoked)
            .map(|t| CtlRow {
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
                online: false,
                has_voiceprint: asr_shared::user_voiceprint_path(t.voiceprint_key(), &t.id)
                    .is_some_and(|p| p.exists()),
            })
            .collect()
    });
    rows.into_iter().filter(|t| t.bound || t.local).collect()
}

#[tauri::command]
pub fn server_overview() -> Result<Overview, String> {
    let settings = ServiceSettings::load();
    let st = status();
    let usage = stats::terminal_usage().unwrap_or_default();
    let online = st.as_ref().map(|s| s.online.as_slice()).unwrap_or(&[]);
    let mut terminals: Vec<TerminalRow> = terminal_rows(st.is_some())
        .into_iter()
        .map(|t| {
            let on = online.iter().find(|o| o.terminal_id == t.terminal_id);
            let u = usage.iter().find(|u| u.terminal_id == t.terminal_id);
            TerminalRow {
                net: on.map(|o| o.net.clone()).unwrap_or(t.last_net),
                online: t.online,
                week_speech_ms: u.map_or(0, |u| u.week.speech_ms),
                week_words: u.map_or(0, |u| u.week.words),
                total_speech_ms: u.map_or(0, |u| u.total.speech_ms),
                total_words: u.map_or(0, |u| u.total.words),
                id: t.terminal_id,
                user_id: t.user_id,
                device_id: t.device_id,
                device_name: t.device_name,
                local: t.local,
                bound: t.bound,
                created_ts: t.created_ts,
                last_login_ts: t.last_login_ts,
                last_logout_ts: t.last_logout_ts,
                has_voiceprint: t.has_voiceprint,
            }
        })
        .collect();
    // 本机在最前；其余在线在前，再按最近登录。
    terminals.sort_by(|a, b| {
        b.local
            .cmp(&a.local)
            .then(b.online.cmp(&a.online))
            .then(b.last_login_ts.cmp(&a.last_login_ts))
    });
    let s = st.as_ref();
    let active_mode = s.map(|s| s.mode).unwrap_or(settings.mode);
    let mode = active_mode.as_str().to_string();
    Ok(Overview {
        enabled: settings.enabled,
        mode,
        port: settings.port,
        wan_host: settings.wan_host.clone(),
        wan_port: settings.wan_port,
        running: s.is_some(),
        paused: s.is_some_and(|s| s.paused),
        engine_online: s.is_some_and(|s| s.engine_online),
        local_realtime_ready: s.is_some_and(|s| s.local_realtime_ready || s.flash_ready),
        llm_configured: s.is_some_and(|s| s.llm_configured),
        load_error: s.map(|s| s.load_error.clone()).unwrap_or_default(),
        model_dir: asr_shared::data_dir().join("models").display().to_string(),
        missing_models: asr_shared::models::missing_models_for_mode(
            &asr_shared::data_dir().join("models"),
            active_mode,
        ),
        models_download_url: asr_shared::models::MODELS_DOWNLOAD_URL.to_string(),
        app_dir: asr_shared::data_dir().display().to_string(),
        lan: settings.lan_endpoint().unwrap_or_default(),
        fingerprint: s
            .map(|s| s.fingerprint.clone())
            .or_else(pairing::cert_fingerprint)
            .unwrap_or_default(),
        online_count: terminals.iter().filter(|t| t.online).count(),
        paired_count: terminals.len(),
        terminals,
    })
}

/// 启动 / 停止（总开关）。前台常驻时 1 秒内自重启跟上；若前台进程此前已退出，点「启动」时顺带拉起同目录 `flashasr`。
#[tauri::command]
pub fn server_set_enabled(enabled: bool) -> Result<(), String> {
    let mut s = ServiceSettings::load();
    s.enabled = enabled;
    s.save().map_err(|_| ERR_IO.to_string())?;
    if enabled {
        ensure_front_running();
    }
    Ok(())
}

#[cfg(target_os = "windows")]
const FRONT_EXE: &str = "flashasr.exe";
#[cfg(not(target_os = "windows"))]
const FRONT_EXE: &str = "flashasr";

/// 检查 `<数据目录>/flashasr.lock` 是否已被前台实例持有；未被持有 ⇒ 拉起同目录的前台程序。
/// 若已有实例在跑（例如处于 `enabled=false` 待机态），`try_lock` 会失败，交给它的 `watch_settings` 自重启即可；
/// 即便极窄窗口内同时拉起，前台自身也有 `instance_lock` 单实例保护。
fn front_lock_held(dir: &std::path::Path) -> bool {
    let path = dir.join("flashasr.lock");
    let Ok(f) = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
    else {
        return false;
    };
    match f.try_lock() {
        Ok(()) => {
            // 能锁上 ⇒ 当前没有前台实例持有锁；`f` 作用域结束即自动释放。
            false
        }
        Err(_) => true,
    }
}

fn ensure_front_running() {
    let dir = asr_shared::data_dir();
    if front_lock_held(&dir) {
        return;
    }
    let exe = dir.join(FRONT_EXE);
    if !exe.is_file() {
        return;
    }
    let _ = spawn_detached_front(&exe);
}

#[cfg(target_os = "windows")]
fn spawn_detached_front(exe: &std::path::Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        CreateProcessW, DETACHED_PROCESS, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTUPINFOW,
    };

    let app: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut cmdline: Vec<u16> = format!("\"{}\"", exe.display())
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let cwd: Option<Vec<u16>> = exe
        .parent()
        .map(|d| d.as_os_str().encode_wide().chain(Some(0)).collect());
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    // SAFETY：缓冲区在调用期间有效，bInheritHandles = FALSE 保证前台不继承 UI / WebView2 的任何句柄。
    unsafe {
        CreateProcessW(
            PCWSTR(app.as_ptr()),
            PWSTR(cmdline.as_mut_ptr()),
            None,
            None,
            false,
            PROCESS_CREATION_FLAGS(DETACHED_PROCESS.0),
            None,
            cwd.as_ref().map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
            &si,
            &mut pi,
        )
    }
    .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
    unsafe {
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
    }
    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn spawn_detached_front(exe: &std::path::Path) -> std::io::Result<()> {
    use std::process::Stdio;
    std::process::Command::new(exe)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
}

/// 保存外网地址（选填；端口 0 = 与本机端口相同）。
#[tauri::command]
pub fn server_save_wan(wan_host: String, wan_port: u16) -> Result<(), String> {
    let mut s = ServiceSettings::load();
    s.wan_host = wan_host.trim().to_string();
    s.wan_port = wan_port;
    s.save().map_err(|_| ERR_IO.to_string())
}

/// 切换服务模式（`realtime` 实时流式 / `flash` 非实时流式）。
/// 严格拦截：必须在服务已停止状态下才允许切换；运行中返回 Err("must_stop_first")。
#[tauri::command]
pub fn server_set_mode(mode: String) -> Result<Overview, String> {
    set_mode(&mode)
}

pub fn set_mode(mode: &str) -> Result<Overview, String> {
    let target_mode =
        asr_shared::settings::ServiceMode::parse(mode).ok_or_else(|| "invalid_mode".to_string())?;

    // 运行状态强制拦截：服务在运行、启动中或 enabled 处于开启状态时严禁切换
    if status().is_some() || ServiceSettings::load().enabled {
        return Err("must_stop_first".to_string());
    }

    let mut settings = ServiceSettings::load();
    settings.mode = target_mode;
    settings.save().map_err(|_| ERR_IO.to_string())?;

    server_overview()
}

#[tauri::command]
pub fn server_set_paused(paused: bool) -> Result<(), String> {
    let req = if paused {
        Request::Pause
    } else {
        Request::Resume
    };
    control::call(&req).map_err(|_| ERR_NOT_RUNNING.to_string())?;
    Ok(())
}

#[derive(Serialize)]
pub struct AddedTerminal {
    #[serde(flatten)]
    pub added: Added,
    /// 二维码（SVG 文本）。
    pub qr_svg: String,
    pub fingerprint: String,
}

#[tauri::command]
pub fn server_add_terminal() -> Result<AddedTerminal, String> {
    let resp = control::call(&Request::AddTerminal).map_err(|_| ERR_NOT_RUNNING.to_string())?;
    let added = match (resp.error.is_empty(), resp.added) {
        (true, Some(a)) => a,
        _ => return Err(ERR_IO.to_string()),
    };
    let qr_svg = qrcode::QrCode::new(added.uri.as_bytes())
        .map(|q| {
            q.render::<qrcode::render::svg::Color>()
                .min_dimensions(220, 220)
                .quiet_zone(true)
                .build()
        })
        .unwrap_or_default();
    Ok(AddedTerminal {
        added,
        qr_svg,
        fingerprint: status().map(|s| s.fingerprint).unwrap_or_default(),
    })
}

#[tauri::command]
pub fn server_revoke(terminal_id: String) -> Result<(), String> {
    match control::call(&Request::Revoke {
        terminal_id: terminal_id.clone(),
    }) {
        Ok(r) if r.error.is_empty() => Ok(()),
        Ok(_) => Err(ERR_NOT_FOUND.to_string()),
        // 前台没在运行：直接改文件（此时没有别的写者）。
        Err(_) => {
            let mut st = TerminalStore::load();
            let vp_key = st
                .get(&terminal_id)
                .map(|t| t.voiceprint_key().to_string())
                .unwrap_or_default();
            if !st.revoke(&terminal_id) {
                return Err(ERR_NOT_FOUND.to_string());
            }
            st.save().map_err(|_| ERR_IO.to_string())?;
            // 吊销：仅当该用户已无其它有效终端时删用户声纹。
            if !vp_key.is_empty() && !st.any_active_with_vp_key(&vp_key, &terminal_id) {
                purge_terminal_voiceprint(&vp_key).map_err(|_| ERR_IO.to_string())?;
            }
            Ok(())
        }
    }
}

/// 重置某终端所属用户的声纹（之后从零重新累积）。
#[tauri::command]
pub fn server_reset_voiceprint(terminal_id: String) -> Result<(), String> {
    match control::call(&Request::ResetVoiceprint {
        terminal_id: terminal_id.clone(),
    }) {
        Ok(r) if r.error.is_empty() => Ok(()),
        Ok(_) => Err(ERR_NOT_FOUND.to_string()),
        // 前台没在运行 ⇒ 引擎也不在：直接删该终端所属用户的声纹档。
        Err(_) => {
            let st = TerminalStore::load();
            let vp_key = st
                .get(&terminal_id)
                .map(|t| t.voiceprint_key().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| terminal_id.clone());
            purge_terminal_voiceprint(&vp_key).map_err(|_| ERR_IO.to_string())
        }
    }
}

#[derive(Serialize)]
pub struct SessionRow {
    pub login_ts: i64,
    pub logout_ts: Option<i64>,
}

/// 某终端最近 20 次登录 / 退出。
#[tauri::command]
pub fn server_sessions(terminal_id: String) -> Result<Vec<SessionRow>, String> {
    stats::terminal_sessions(&terminal_id, 20)
        .map(|v| {
            v.into_iter()
                .map(|s| SessionRow {
                    login_ts: s.login_ts,
                    logout_ts: s.logout_ts,
                })
                .collect()
        })
        .map_err(|_| ERR_IO.to_string())
}

/// 打开模型目录 / 程序目录（日志在程序目录：`flashasr.log`、`flashasr-engine.log`）。
#[tauri::command]
pub fn open_folder(kind: String) -> Result<(), String> {
    let dir = asr_shared::data_dir();
    let dir = if kind == "models" {
        // 模型还没放 ⇒ 文件夹可能不存在：先建好再打开（用户把模型放进去即可）。
        let d = dir.join("models");
        let _ = std::fs::create_dir_all(&d);
        d
    } else {
        dir
    };
    #[cfg(target_os = "windows")]
    let r = std::process::Command::new("explorer").arg(&dir).spawn();
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(&dir).spawn();
    r.map(|_| ()).map_err(|_| ERR_IO.to_string())
}

/// MODELS-PACK：用默认浏览器打开模型包下载页。只开固定地址（不收前端传来的网址）。
#[tauri::command]
pub fn open_models_download() -> Result<(), String> {
    let url = asr_shared::models::MODELS_DOWNLOAD_URL;
    #[cfg(target_os = "windows")]
    let r = std::process::Command::new("explorer").arg(url).spawn();
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(url).spawn();
    r.map(|_| ()).map_err(|_| ERR_IO.to_string())
}

#[derive(Serialize)]
pub struct AppInfo {
    pub version: String,
    pub data_dir: String,
}

#[tauri::command]
pub fn app_info() -> AppInfo {
    AppInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        data_dir: asr_shared::data_dir().display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_lock_held_detects_active_lock_and_releases_probe() {
        let dir = std::env::temp_dir().join(format!(
            "flashasr_server_test_dir_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        assert!(!front_lock_held(&dir));
        assert!(!front_lock_held(&dir));

        let lock_path = dir.join("flashasr.lock");
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .unwrap();
        f.try_lock().unwrap();

        assert!(front_lock_held(&dir));

        drop(f);
        assert!(!front_lock_held(&dir));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
