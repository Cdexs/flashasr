//! FLASH-P2b-02：托盘（Windows）。
//!
//! - 菜单：打开管理界面 / 暂停接入（勾选）/ 退出；双击图标 = 打开管理界面。
//! - 图标提示每 2 秒刷新：服务已关闭 / 引擎启动中 / 模型加载中 / 模型加载失败 / 已暂停 / 运行中（N 个终端在线）。
//! - 独立线程跑自己的消息循环：菜单弹出时是模态的，只卡这条线程，不影响识别与对外服务。
//!   （voice-ime 的托盘冻结问题来自菜单与热键共用一条线程；这里没有热键。）
//! - 管理界面 `flashasr-ui` 在本程序旁边；它自己保证单实例（再开一次 = 把已开的窗口提到前面）。
//! - 菜单文字跟系统界面语言（简体 / 繁體 / English）。
//!
//! macOS：本期不出 macOS 包，菜单栏图标要在主线程跑事件循环，届时另做（见 MACOS-HANDOFF）。

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use tray_icon::menu::{
    CheckMenuItem, Icon as MenuIcon, IconMenuItem, Menu, MenuEvent, PredefinedMenuItem, Submenu,
};
use tray_icon::{Icon, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PostThreadMessageW, SetTimer, TranslateMessage, MSG, WM_QUIT,
    WM_TIMER,
};

use crate::asr_shared::settings::{ServiceMode, ServiceSettings};
use crate::ws::Shared;

/// 服务在跑时由 `run()` 填上；没填 = 总开关关着。
pub static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();

const UI_EXE: &str = "flashasr-ui.exe";
const REFRESH_MS: u32 = 2000;
/// 与 `build.rs` 里 winres `set_icon` 的资源号一致（winres 缺省用 1）。
const ICON_RESOURCE_ID: u16 = 1;

static THREAD_ID: AtomicU32 = AtomicU32::new(0);
static DONE: AtomicBool = AtomicBool::new(false);

/// 16×16 菜单项图标（内嵌 RGBA 像素，零外部图片依赖）。
const MENU_ICON_SIZE: u32 = 16;

fn build_menu_icon(grid: &[&str; 16], rgba: [u8; 4]) -> Option<MenuIcon> {
    let mut buf = vec![0u8; (MENU_ICON_SIZE * MENU_ICON_SIZE * 4) as usize];
    for (y, row) in grid.iter().enumerate() {
        for (x, ch) in row.chars().take(16).enumerate() {
            if ch != '.' && ch != ' ' {
                let idx = (y * 16 + x) * 4;
                buf[idx..idx + 4].copy_from_slice(&rgba);
            }
        }
    }
    MenuIcon::from_rgba(buf, MENU_ICON_SIZE, MENU_ICON_SIZE).ok()
}

/// 打开管理界面：电光蓝窗口图标
fn icon_manager() -> Option<MenuIcon> {
    #[rustfmt::skip]
    const G: [&str; 16] = [
        "................",
        "..############..",
        ".##############.",
        ".##..##..######.",
        ".##############.",
        ".##..........##.",
        ".##.####.##..##.",
        ".##.####.##..##.",
        ".##..........##.",
        ".##.##.####..##.",
        ".##.##.####..##.",
        ".##..........##.",
        ".##############.",
        "..############..",
        "................",
        "................",
    ];
    build_menu_icon(&G, [0x25, 0x63, 0xEB, 0xFF])
}

/// 以实时流式启动：翠绿声波图标
fn icon_realtime() -> Option<MenuIcon> {
    #[rustfmt::skip]
    const G: [&str; 16] = [
        "................",
        ".......##.......",
        ".......##.......",
        "....##.##.##....",
        "....##.##.##....",
        ".##.##.##.##.##.",
        ".##.##.##.##.##.",
        ".##.##.##.##.##.",
        ".##.##.##.##.##.",
        ".##.##.##.##.##.",
        "....##.##.##....",
        "....##.##.##....",
        ".......##.......",
        ".......##.......",
        "................",
        "................",
    ];
    build_menu_icon(&G, [0x10, 0xB9, 0x81, 0xFF])
}

/// 以极速转写（Flash）启动：琥珀金闪电图标
fn icon_flash() -> Option<MenuIcon> {
    #[rustfmt::skip]
    const G: [&str; 16] = [
        "................",
        "........####....",
        ".......####.....",
        "......####......",
        ".....####.......",
        "....####........",
        "...##########...",
        "...##########...",
        "........####....",
        ".......####.....",
        "......####......",
        ".....####.......",
        "....####........",
        "....###.........",
        "................",
        "................",
    ];
    build_menu_icon(&G, [0xF5, 0x9E, 0x0B, 0xFF])
}

/// 停止服务：柔和红圆角停止方块
fn icon_stop() -> Option<MenuIcon> {
    #[rustfmt::skip]
    const G: [&str; 16] = [
        "................",
        "................",
        "................",
        "....########....",
        "...##########...",
        "...##########...",
        "...##########...",
        "...##########...",
        "...##########...",
        "...##########...",
        "...##########...",
        "...##########...",
        "....########....",
        "................",
        "................",
        "................",
    ];
    build_menu_icon(&G, [0xEF, 0x44, 0x44, 0xFF])
}

/// 退出：中性灰电源图标
fn icon_exit() -> Option<MenuIcon> {
    #[rustfmt::skip]
    const G: [&str; 16] = [
        "................",
        ".......##.......",
        ".......##.......",
        "....##.##.##....",
        "...##..##..##...",
        "..##...##...##..",
        "..##...##...##..",
        "..##...##...##..",
        "..##........##..",
        "..##........##..",
        "...##......##...",
        "....##....##....",
        ".....######.....",
        "................",
        "................",
        "................",
    ];
    build_menu_icon(&G, [0x64, 0x74, 0x8B, 0xFF])
}

struct Strings {
    open: &'static str,
    mode_menu: &'static str,
    mode_realtime: &'static str,
    mode_flash: &'static str,
    start_realtime: &'static str,
    start_flash: &'static str,
    stop_service: &'static str,
    pause: &'static str,
    exit: &'static str,
    off: &'static str,
    engine_starting: &'static str,
    loading: &'static str,
    load_failed: &'static str,
    paused: &'static str,
    /// `{n}` = 在线终端数。
    running: &'static str,
    running_flash: &'static str,
}

const ZH_HANS: Strings = Strings {
    open: "打开管理界面",
    mode_menu: "服务模式",
    mode_realtime: "实时流式",
    mode_flash: "极速转写 (Flash)",
    start_realtime: "以实时流式启动",
    start_flash: "以极速转写启动",
    stop_service: "停止服务",
    pause: "暂停接入",
    exit: "退出",
    off: "识别服务已关闭",
    engine_starting: "识别引擎启动中",
    loading: "模型加载中",
    load_failed: "模型加载失败，请打开管理界面查看",
    paused: "已暂停接入",
    running: "运行中 · {n} 个终端在线",
    running_flash: "运行中（极速转写）",
};

const ZH_HANT: Strings = Strings {
    open: "開啟管理介面",
    mode_menu: "服務模式",
    mode_realtime: "即時串流",
    mode_flash: "極速轉寫 (Flash)",
    start_realtime: "以即時串流啟動",
    start_flash: "以極速轉寫啟動",
    stop_service: "停止服務",
    pause: "暫停接入",
    exit: "結束",
    off: "辨識服務已關閉",
    engine_starting: "辨識引擎啟動中",
    loading: "模型載入中",
    load_failed: "模型載入失敗，請開啟管理介面查看",
    paused: "已暫停接入",
    running: "執行中 · {n} 個終端在線",
    running_flash: "執行中（極速轉寫）",
};

const EN: Strings = Strings {
    open: "Open Manager",
    mode_menu: "Service Mode",
    mode_realtime: "Realtime",
    mode_flash: "Flash",
    start_realtime: "Start in Realtime Mode",
    start_flash: "Start in Flash Mode",
    stop_service: "Stop Service",
    pause: "Pause Connections",
    exit: "Exit",
    off: "Recognition service is off",
    engine_starting: "Engine starting",
    loading: "Loading models",
    load_failed: "Model loading failed — open the manager for details",
    paused: "Connections paused",
    running: "Running · {n} terminal(s) online",
    running_flash: "Running (Flash)",
};

/// 系统界面语言 ⇒ 菜单文字。中文按地区分简繁（台港澳 ⇒ 繁體），其余英文。
fn strings() -> &'static Strings {
    let lang = unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() };
    pick(lang)
}

fn pick(langid: u16) -> &'static Strings {
    const LANG_CHINESE: u16 = 0x04;
    if langid & 0x3ff != LANG_CHINESE {
        return &EN;
    }
    match langid {
        0x0404 | 0x0c04 | 0x1404 | 0x7c04 => &ZH_HANT,
        _ => &ZH_HANS,
    }
}

/// 图标提示文字（纯函数，便于单测）。
fn tooltip(s: &Strings, shared: Option<&Shared>) -> String {
    let text = match shared {
        None => s.off.to_string(),
        Some(sh) => {
            let st = sh.status();
            let ready = match st.mode {
                ServiceMode::Realtime => st.local_realtime_ready,
                ServiceMode::Flash => st.flash_ready,
            };
            if !st.engine_online {
                s.engine_starting.to_string()
            } else if !st.load_error.is_empty() {
                s.load_failed.to_string()
            } else if !ready {
                s.loading.to_string()
            } else if st.paused {
                s.paused.to_string()
            } else if st.mode == ServiceMode::Flash {
                s.running_flash.to_string()
            } else {
                s.running.replace("{n}", &st.online.len().to_string())
            }
        }
    };
    format!("flashasr · {text}")
}

/// 保存托盘选定的运行模式 / 启停开关；`watch_settings` 会在 1 秒内平滑重启服务生效。
fn apply_mode_setting(mode: ServiceMode, force_enable: Option<bool>) {
    let mut cfg = ServiceSettings::load();
    cfg.mode = mode;
    if let Some(en) = force_enable {
        cfg.enabled = en;
    }
    if let Err(e) = cfg.save() {
        log::warn!("[flashasr] 托盘保存设置失败：{e}");
    }
}

fn apply_stop_service() {
    let mut cfg = ServiceSettings::load();
    cfg.enabled = false;
    if let Err(e) = cfg.save() {
        log::warn!("[flashasr] 托盘停止服务写入失败：{e}");
    }
}

pub fn start() {
    if let Err(e) = std::thread::Builder::new().name("tray".into()).spawn(run) {
        log::warn!("[flashasr] 托盘线程启动失败：{e}");
    }
}

/// 退出 / 自重启前调用：让托盘线程收掉图标（`process::exit` 不跑析构，不收会在任务栏留幽灵图标）。最多等 1 秒。
pub fn shutdown() {
    let id = THREAD_ID.load(Ordering::Acquire);
    if id == 0 {
        return;
    }
    unsafe {
        let _ = PostThreadMessageW(id, WM_QUIT, WPARAM(0), LPARAM(0));
    }
    let deadline = Instant::now() + Duration::from_secs(1);
    while !DONE.load(Ordering::Acquire) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct TrayItems {
    mode_realtime: CheckMenuItem,
    mode_flash: CheckMenuItem,
    start_realtime: IconMenuItem,
    start_flash: IconMenuItem,
    stop_service: IconMenuItem,
    pause: CheckMenuItem,
}

fn run() {
    let s = strings();
    let cfg = ServiceSettings::load();
    let running = SHARED.get().is_some();
    let cur_mode = SHARED.get().map(|sh| sh.mode).unwrap_or(cfg.mode);

    let open = IconMenuItem::new(s.open, true, icon_manager(), None);
    let mode_realtime = CheckMenuItem::new(
        s.mode_realtime,
        true,
        cur_mode == ServiceMode::Realtime,
        None,
    );
    let mode_flash = CheckMenuItem::new(s.mode_flash, true, cur_mode == ServiceMode::Flash, None);
    let mode_sub = Submenu::new(s.mode_menu, true);
    if let Err(e) = mode_sub.append_items(&[&mode_realtime, &mode_flash]) {
        log::warn!("[flashasr] 托盘模式子菜单创建失败：{e}");
        return;
    }

    let start_realtime = IconMenuItem::new(s.start_realtime, !running, icon_realtime(), None);
    let start_flash = IconMenuItem::new(s.start_flash, !running, icon_flash(), None);
    let stop_service = IconMenuItem::new(s.stop_service, running, icon_stop(), None);
    let pause = CheckMenuItem::new(s.pause, running, false, None);
    let exit = IconMenuItem::new(s.exit, true, icon_exit(), None);

    let menu = Menu::new();
    if let Err(e) = menu.append_items(&[
        &open,
        &PredefinedMenuItem::separator(),
        &mode_sub,
        &start_realtime,
        &start_flash,
        &stop_service,
        &pause,
        &PredefinedMenuItem::separator(),
        &exit,
    ]) {
        log::warn!("[flashasr] 托盘菜单创建失败：{e}");
        return;
    }
    let items = TrayItems {
        mode_realtime,
        mode_flash,
        start_realtime,
        start_flash,
        stop_service,
        pause,
    };

    let mut b = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip(tooltip(s, SHARED.get().map(|a| a.as_ref())));
    match Icon::from_resource(ICON_RESOURCE_ID, None) {
        Ok(i) => b = b.with_icon(i),
        Err(e) => log::warn!("[flashasr] 托盘图标读取失败：{e}"),
    }
    let tray = match b.build() {
        Ok(t) => t,
        Err(e) => {
            log::warn!("[flashasr] 托盘创建失败：{e}");
            return;
        }
    };
    THREAD_ID.store(unsafe { GetCurrentThreadId() }, Ordering::Release);
    unsafe {
        SetTimer(HWND::default(), 0, REFRESH_MS, None);
    }
    let mut msg = MSG::default();
    loop {
        if unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) }.0 <= 0 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            if ev.id == *open.id() {
                open_ui();
            } else if ev.id == *items.mode_realtime.id() {
                log::info!("[flashasr] 托盘选择服务模式：realtime");
                apply_mode_setting(ServiceMode::Realtime, None);
                refresh(&tray, &items, s);
            } else if ev.id == *items.mode_flash.id() {
                log::info!("[flashasr] 托盘选择服务模式：flash");
                apply_mode_setting(ServiceMode::Flash, None);
                refresh(&tray, &items, s);
            } else if ev.id == *items.start_realtime.id() {
                log::info!("[flashasr] 托盘以实时流式模式启动服务");
                apply_mode_setting(ServiceMode::Realtime, Some(true));
                refresh(&tray, &items, s);
            } else if ev.id == *items.start_flash.id() {
                log::info!("[flashasr] 托盘以极速转写模式启动服务");
                apply_mode_setting(ServiceMode::Flash, Some(true));
                refresh(&tray, &items, s);
            } else if ev.id == *items.stop_service.id() {
                log::info!("[flashasr] 托盘停止服务");
                apply_stop_service();
                refresh(&tray, &items, s);
            } else if ev.id == *items.pause.id() {
                if let Some(sh) = SHARED.get() {
                    sh.set_paused(items.pause.is_checked());
                }
                refresh(&tray, &items, s);
            } else if ev.id == *exit.id() {
                log::info!("[flashasr] 托盘「退出」");
                crate::asr_shared::control::GatewayInfo::remove();
                drop(tray);
                std::process::exit(0);
            }
        }
        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } = ev
            {
                open_ui();
            }
        }
        if msg.message == WM_TIMER {
            refresh(&tray, &items, s);
        }
    }
    drop(tray);
    DONE.store(true, Ordering::Release);
}

/// 刷新提示文字、服务模式勾选、启停项与「暂停」勾选（管理界面经控制通道/配置文件改的也会同步）。
fn refresh(tray: &TrayIcon, items: &TrayItems, s: &Strings) {
    let shared = SHARED.get().map(|a| a.as_ref());
    let running = shared.is_some();
    let mode = shared
        .map(|sh| sh.mode)
        .unwrap_or_else(|| ServiceSettings::load().mode);
    let _ = tray.set_tooltip(Some(tooltip(s, shared)));
    items
        .mode_realtime
        .set_checked(mode == ServiceMode::Realtime);
    items.mode_flash.set_checked(mode == ServiceMode::Flash);
    items.start_realtime.set_enabled(!running);
    items.start_flash.set_enabled(!running);
    items.stop_service.set_enabled(running);
    items.pause.set_enabled(running);
    items
        .pause
        .set_checked(shared.is_some_and(|sh| sh.status().paused));
}

fn open_ui() {
    let Some(exe) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(UI_EXE)))
    else {
        return;
    };
    if let Err(e) = spawn_detached_ui(&exe) {
        log::warn!("[flashasr] 打开管理界面失败（{}）：{e}", exe.display());
    }
}

/// 独立拉起管理界面，不继承本进程任何句柄（监听套接字、`flashasr.lock`、管道等）。
/// Windows 上 `std::process::Command::spawn` 默认 `bInheritHandles = TRUE`，会让 `flashasr-ui`
/// 及其 WebView2 子进程继承本进程的 7860 监听套接字与单实例锁 —— 之后点「停止」再点「启动」时，
/// 旧实例虽已退出，管理界面仍握着旧套接字与旧锁，导致新实例抢锁超时或端口报 `os error 10048`。
#[cfg(target_os = "windows")]
fn spawn_detached_ui(exe: &std::path::Path) -> std::io::Result<()> {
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
    // SAFETY：缓冲区在调用期间有效，bInheritHandles = FALSE 阻断一切句柄继承；返回句柄立即关闭。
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
fn spawn_detached_ui(exe: &std::path::Path) -> std::io::Result<()> {
    use std::process::Stdio;
    std::process::Command::new(exe)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_pick() {
        assert_eq!(pick(0x0804).open, ZH_HANS.open, "简体中文（中国）");
        assert_eq!(pick(0x1004).open, ZH_HANS.open, "新加坡");
        assert_eq!(pick(0x0404).open, ZH_HANT.open, "台湾");
        assert_eq!(pick(0x0c04).open, ZH_HANT.open, "香港");
        assert_eq!(pick(0x0409).open, EN.open, "英语");
        assert_eq!(pick(0x0411).open, EN.open, "日语 ⇒ 英文");
    }

    #[test]
    fn tooltip_when_service_off() {
        assert_eq!(tooltip(&ZH_HANS, None), "flashasr · 识别服务已关闭");
    }
}
