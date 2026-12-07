//! 开机自动启动与后台托盘常驻模块。
//!
//! - Windows：通过当前用户注册表 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
//!   管理自启，并使用原生 `Shell_NotifyIconW` 提供系统托盘图标与右键菜单。
//! - Linux（麒麟）：通过 `~/.config/autostart/lanlink.desktop` 管理桌面会话自启。

use std::path::Path;
#[cfg(not(windows))]
use std::path::PathBuf;

/// 启动参数中是否请求以静默后台模式启动（常用于开机自启）。
pub fn launched_in_background() -> bool {
    std::env::args().any(|a| a == "--background" || a == "--minimized")
}

/// 构造 Windows Run 注册表值：带双引号路径与 `--background` 参数。
pub fn build_win_run_value(exe: &Path) -> String {
    format!("\"{}\" --background", exe.display())
}

/// 构造 Linux XDG autostart `.desktop` 文件内容。
pub fn build_autostart_desktop_entry(exe: &Path) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=lanlink 远程控制\n\
         Comment=lanlink 远程控制与后台常驻服务\n\
         Exec=\"{}\" --background\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n",
        exe.display()
    )
}

#[cfg(not(windows))]
fn linux_autostart_file() -> PathBuf {
    let cfg_home = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            std::env::home_dir()
                .unwrap_or_default()
                .join(".config")
        });
    cfg_home.join("autostart").join("lanlink.desktop")
}

/// 查询当前是否已配置开机自动启动。
pub fn is_autostart_enabled() -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let task = std::process::Command::new("schtasks")
            .args(["/Query", "/TN", "LanlinkAutostart"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        if matches!(task, Ok(o) if o.status.success()) {
            return true;
        }
        let out = std::process::Command::new("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                "Lanlink",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        matches!(out, Ok(o) if o.status.success())
    }
    #[cfg(not(windows))]
    {
        linux_autostart_file().is_file()
    }
}

/// 开启或关闭开机自动启动。
pub fn set_autostart(enabled: bool) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("获取当前程序路径失败：{e}"))?;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        if enabled {
            if crate::local::is_elevated() {
                let tr = format!("\"{}\" --background --from-task", exe.display());
                let task_out = std::process::Command::new("schtasks")
                    .args([
                        "/Create",
                        "/TN",
                        "LanlinkAutostart",
                        "/TR",
                        &tr,
                        "/SC",
                        "ONLOGON",
                        "/RL",
                        "HIGHEST",
                        "/F",
                    ])
                    .creation_flags(CREATE_NO_WINDOW)
                    .output()
                    .map_err(|e| format!("调用 schtasks.exe 失败：{e}"))?;
                if task_out.status.success() {
                    let _ = std::process::Command::new("reg")
                        .args([
                            "delete",
                            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                            "/v",
                            "Lanlink",
                            "/f",
                        ])
                        .creation_flags(CREATE_NO_WINDOW)
                        .output();
                    return Ok("已开启开机自动启动（管理员最高权限，免弹窗后台常驻）".to_string());
                }
            }
            let val = build_win_run_value(&exe);
            let out = std::process::Command::new("reg")
                .args([
                    "add",
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                    "/v",
                    "Lanlink",
                    "/t",
                    "REG_SZ",
                    "/d",
                    &val,
                    "/f",
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .map_err(|e| format!("调用 reg.exe 失败：{e}"))?;
            if out.status.success() {
                Ok("已开启开机自动启动（后台静默常驻）".to_string())
            } else {
                Err(format!(
                    "写入启动项失败：{}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ))
            }
        } else {
            let _ = std::process::Command::new("schtasks")
                .args(["/Delete", "/TN", "LanlinkAutostart", "/F"])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
            let _ = std::process::Command::new("reg")
                .args([
                    "delete",
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                    "/v",
                    "Lanlink",
                    "/f",
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
            Ok("已关闭开机自动启动".to_string())
        }
    }
    #[cfg(not(windows))]
    {
        let path = linux_autostart_file();
        if enabled {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)
                    .map_err(|e| format!("创建 autostart 目录失败：{e}"))?;
            }
            let content = build_autostart_desktop_entry(&exe);
            std::fs::write(&path, content)
                .map_err(|e| format!("写入 {} 失败：{e}", path.display()))?;
            Ok(format!("已开启开机自动启动（{}）", path.display()))
        } else {
            if path.exists() {
                std::fs::remove_file(&path)
                    .map_err(|e| format!("删除 {} 失败：{e}", path.display()))?;
            }
            Ok("已关闭开机自动启动".to_string())
        }
    }
}

/// 启动系统托盘后台线程（Windows 原生托盘；其它平台由窗口常驻处理）。
#[cfg(windows)]
pub fn spawn_tray(
    show_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    quit_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ui_ctx: std::sync::Arc<std::sync::Mutex<Option<egui::Context>>>,
) {
    win_tray::spawn(show_flag, quit_flag, ui_ctx);
}

#[cfg(not(windows))]
pub fn spawn_tray(
    _show_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    _quit_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    _ui_ctx: std::sync::Arc<std::sync::Mutex<Option<egui::Context>>>,
) {
}

#[cfg(windows)]
mod win_tray {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    type Hwnd = *mut c_void;
    type Hinstance = *mut c_void;
    type Hmenu = *mut c_void;
    type Hicon = *mut c_void;
    type WndProc = unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize;

    const WM_DESTROY: u32 = 0x0002;
    const WM_COMMAND: u32 = 0x0111;
    const WM_APP: u32 = 0x8000;
    const WM_TRAY: u32 = WM_APP + 1;
    const WM_LBUTTONUP: isize = 0x0202;
    const WM_LBUTTONDBLCLK: isize = 0x0203;
    const WM_RBUTTONUP: isize = 0x0205;

    const NIM_ADD: u32 = 0x0000_0000;
    const NIM_DELETE: u32 = 0x0000_0002;
    const NIF_MESSAGE: u32 = 0x0000_0001;
    const NIF_ICON: u32 = 0x0000_0002;
    const NIF_TIP: u32 = 0x0000_0004;

    const MF_STRING: u32 = 0x0000_0000;
    const MF_SEPARATOR: u32 = 0x0000_0800;
    const TPM_RIGHTBUTTON: u32 = 0x0002;
    const IDI_APPLICATION: *const u16 = 32512usize as *const u16;

    const CMD_SHOW: usize = 1001;
    const CMD_QUIT: usize = 1002;

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct Msg {
        hwnd: Hwnd,
        message: u32,
        w_param: usize,
        l_param: isize,
        time: u32,
        pt: Point,
        l_private: u32,
    }

    #[repr(C)]
    struct WndClassW {
        style: u32,
        lpfn_wnd_proc: WndProc,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: Hinstance,
        h_icon: Hicon,
        h_cursor: *mut c_void,
        hbr_background: *mut c_void,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
    }

    #[repr(C)]
    struct NotifyIconDataW {
        cb_size: u32,
        hwnd: Hwnd,
        u_id: u32,
        u_flags: u32,
        u_callback_message: u32,
        h_icon: Hicon,
        sz_tip: [u16; 128],
        dw_state: u32,
        dw_state_mask: u32,
        sz_info: [u16; 256],
        u_timeout_or_version: u32,
        sz_info_title: [u16; 64],
        dw_info_flags: u32,
        guid_item: [u8; 16],
        h_balloon_icon: Hicon,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterClassW(wc: *const WndClassW) -> u16;
        fn CreateWindowExW(
            ex_style: u32,
            class_name: *const u16,
            window_name: *const u16,
            style: u32,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
            parent: Hwnd,
            menu: Hmenu,
            instance: Hinstance,
            param: *mut c_void,
        ) -> Hwnd;
        fn DefWindowProcW(hwnd: Hwnd, msg: u32, wp: usize, lp: isize) -> isize;
        fn GetMessageW(msg: *mut Msg, hwnd: Hwnd, min: u32, max: u32) -> i32;
        fn TranslateMessage(msg: *const Msg) -> i32;
        fn DispatchMessageW(msg: *const Msg) -> isize;
        fn PostQuitMessage(code: i32);
        fn LoadIconW(instance: Hinstance, name: *const u16) -> Hicon;
        fn CreatePopupMenu() -> Hmenu;
        fn AppendMenuW(menu: Hmenu, flags: u32, id: usize, item: *const u16) -> i32;
        fn TrackPopupMenu(
            menu: Hmenu,
            flags: u32,
            x: i32,
            y: i32,
            reserved: i32,
            hwnd: Hwnd,
            rect: *const c_void,
        ) -> i32;
        fn DestroyMenu(menu: Hmenu) -> i32;
        fn GetCursorPos(pt: *mut Point) -> i32;
        fn SetForegroundWindow(hwnd: Hwnd) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> Hinstance;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn Shell_NotifyIconW(message: u32, data: *const NotifyIconDataW) -> i32;
    }

    struct TrayState {
        show: Arc<AtomicBool>,
        quit: Arc<AtomicBool>,
        ctx: Arc<Mutex<Option<egui::Context>>>,
    }

    static TRAY_STATE: OnceLock<TrayState> = OnceLock::new();

    fn wake_ui(st: &TrayState) {
        if let Ok(guard) = st.ctx.lock() {
            if let Some(c) = guard.as_ref() {
                c.request_repaint();
            }
        }
    }

    fn utf16z(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe extern "system" fn wnd_proc(hwnd: Hwnd, msg: u32, wp: usize, lp: isize) -> isize {
        match msg {
            WM_TRAY => {
                if lp == WM_LBUTTONUP || lp == WM_LBUTTONDBLCLK {
                    if let Some(st) = TRAY_STATE.get() {
                        st.show.store(true, Ordering::Relaxed);
                        wake_ui(st);
                    }
                } else if lp == WM_RBUTTONUP {
                    let menu = unsafe { CreatePopupMenu() };
                    if !menu.is_null() {
                        let t_show = utf16z("打开 lanlink 主界面");
                        let t_quit = utf16z("彻底退出 lanlink");
                        unsafe {
                            AppendMenuW(menu, MF_STRING, CMD_SHOW, t_show.as_ptr());
                            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
                            AppendMenuW(menu, MF_STRING, CMD_QUIT, t_quit.as_ptr());
                            let mut pt = Point { x: 0, y: 0 };
                            GetCursorPos(&mut pt);
                            SetForegroundWindow(hwnd);
                            TrackPopupMenu(menu, TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, std::ptr::null());
                            DestroyMenu(menu);
                        }
                    }
                }
                0
            }
            WM_COMMAND => {
                let cmd = wp & 0xffff;
                if let Some(st) = TRAY_STATE.get() {
                    if cmd == CMD_SHOW {
                        st.show.store(true, Ordering::Relaxed);
                        wake_ui(st);
                    } else if cmd == CMD_QUIT {
                        st.quit.store(true, Ordering::Relaxed);
                        wake_ui(st);
                    }
                }
                0
            }
            WM_DESTROY => {
                unsafe { PostQuitMessage(0) };
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
        }
    }

    pub fn spawn(
        show_flag: Arc<AtomicBool>,
        quit_flag: Arc<AtomicBool>,
        ui_ctx: Arc<Mutex<Option<egui::Context>>>,
    ) {
        let _ = TRAY_STATE.set(TrayState {
            show: show_flag,
            quit: quit_flag,
            ctx: ui_ctx,
        });
        std::thread::spawn(|| unsafe {
            let hinst = GetModuleHandleW(std::ptr::null());
            let cls = utf16z("LanlinkTrayMsgWnd");
            let wc = WndClassW {
                style: 0,
                lpfn_wnd_proc: wnd_proc,
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance: hinst,
                h_icon: std::ptr::null_mut(),
                h_cursor: std::ptr::null_mut(),
                hbr_background: std::ptr::null_mut(),
                lpsz_menu_name: std::ptr::null(),
                lpsz_class_name: cls.as_ptr(),
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                0,
                cls.as_ptr(),
                cls.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                (-3isize) as Hwnd, // HWND_MESSAGE
                std::ptr::null_mut(),
                hinst,
                std::ptr::null_mut(),
            );
            if hwnd.is_null() {
                return;
            }
            let mut nid: NotifyIconDataW = std::mem::zeroed();
            nid.cb_size = std::mem::size_of::<NotifyIconDataW>() as u32;
            nid.hwnd = hwnd;
            nid.u_id = 1;
            nid.u_flags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            nid.u_callback_message = WM_TRAY;
            nid.h_icon = LoadIconW(std::ptr::null_mut(), IDI_APPLICATION);
            let tip = "lanlink 远程控制（后台常驻）";
            for (i, ch) in tip.encode_utf16().take(127).enumerate() {
                nid.sz_tip[i] = ch;
            }
            Shell_NotifyIconW(NIM_ADD, &nid);

            let mut msg: Msg = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            Shell_NotifyIconW(NIM_DELETE, &nid);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_windows_run_value_with_background_flag() {
        let p = Path::new(r"C:\Program Files\lanlink\lanlink-gui.exe");
        assert_eq!(
            build_win_run_value(p),
            r#""C:\Program Files\lanlink\lanlink-gui.exe" --background"#
        );
    }

    #[test]
    fn builds_linux_autostart_desktop_entry() {
        let p = Path::new("/home/mis/.local/lanlink/bin/lanlink-gui");
        let text = build_autostart_desktop_entry(p);
        assert!(text.contains("Type=Application"));
        assert!(text.contains(r#"Exec="/home/mis/.local/lanlink/bin/lanlink-gui" --background"#));
        assert!(text.contains("X-GNOME-Autostart-enabled=true"));
    }
}
