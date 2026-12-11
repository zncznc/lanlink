//! Windows `SYSTEM` 服务宿主（`lanlink-host --service`）。
//!
//! 以 `LocalSystem` 在 Session 0 运行，监听当前物理/控制台活动会话
//! （`WTSGetActiveConsoleSessionId`），将自身的 `SYSTEM` 令牌复制并绑定到该会话后
//! 拉起 `lanlink-host.exe` 工作进程（`winsta0\default`）。
//!
//! 这样工作进程以 `NT AUTHORITY\SYSTEM` 身份运行在交互桌面会话中：
//! - 彻底消除 UIPI 提权窗口拦截；
//! - 配合 `SetThreadDesktop(OpenInputDesktop(...))` 可在锁屏与 UAC 安全桌面下
//!   继续抓屏与注入键鼠。

use std::path::PathBuf;

/// 服务名称（与 NSIS 安装脚本 `sc create LanlinkService` 一致）。
pub const SERVICE_NAME: &str = "LanlinkService";

/// Windows 服务模式下共享配置文件路径：`%ProgramData%\lanlink\host.json`。
pub fn shared_config_path() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("lanlink").join("host.json")
}

/// 构造服务拉起工作进程的命令行参数。
pub fn worker_args(config_path: &std::path::Path) -> Vec<String> {
    vec![
        "--config".to_string(),
        config_path.to_string_lossy().into_owned(),
    ]
}

#[cfg(windows)]
mod imp {
    use super::{shared_config_path, worker_args, SERVICE_NAME};
    use std::ffi::c_void;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicIsize, Ordering};

    const SERVICE_WIN32_OWN_PROCESS: u32 = 0x0000_0010;
    const SERVICE_START_PENDING: u32 = 0x0000_0002;
    const SERVICE_RUNNING: u32 = 0x0000_0004;
    const SERVICE_STOP_PENDING: u32 = 0x0000_0003;
    const SERVICE_STOPPED: u32 = 0x0000_0001;

    const SERVICE_ACCEPT_STOP: u32 = 0x0000_0001;
    const SERVICE_ACCEPT_SHUTDOWN: u32 = 0x0000_0004;
    const SERVICE_ACCEPT_SESSIONCHANGE: u32 = 0x0000_0080;

    const SERVICE_CONTROL_STOP: u32 = 0x0000_0001;
    const SERVICE_CONTROL_INTERROGATE: u32 = 0x0000_0004;
    const SERVICE_CONTROL_SHUTDOWN: u32 = 0x0000_0005;
    const SERVICE_CONTROL_SESSIONCHANGE: u32 = 0x0000_000E;

    const TOKEN_ALL_ACCESS: u32 = 0x000F_01FF;
    const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
    const SECURITY_IDENTIFICATION: u32 = 1;
    const TOKEN_PRIMARY: u32 = 1;
    const TOKEN_SESSION_ID: u32 = 12;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_UNICODE_ENVIRONMENT: u32 = 0x0000_0400;
    const STARTF_USESHOWWINDOW: u32 = 0x0000_0001;
    const STARTF_USESTDHANDLES: u32 = 0x0000_0100;
    const SW_HIDE: u16 = 0;

    const WAIT_OBJECT_0: u32 = 0;
    const STILL_ACTIVE: u32 = 259;

    #[repr(C)]
    struct ServiceTableEntryW {
        lp_service_name: *const u16,
        lp_service_proc: Option<unsafe extern "system" fn(u32, *mut *mut u16)>,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ServiceStatus {
        dw_service_type: u32,
        dw_current_state: u32,
        dw_controls_accepted: u32,
        dw_win32_exit_code: u32,
        dw_service_specific_exit_code: u32,
        dw_check_point: u32,
        dw_wait_hint: u32,
    }

    #[repr(C)]
    struct StartupInfoW {
        cb: u32,
        lp_reserved: *mut u16,
        lp_desktop: *mut u16,
        lp_title: *mut u16,
        dw_x: u32,
        dw_y: u32,
        dw_x_size: u32,
        dw_y_size: u32,
        dw_x_count_chars: u32,
        dw_y_count_chars: u32,
        dw_fill_attribute: u32,
        dw_flags: u32,
        w_show_window: u16,
        cb_reserved2: u16,
        lp_reserved2: *mut u8,
        h_std_input: *mut c_void,
        h_std_output: *mut c_void,
        h_std_error: *mut c_void,
    }

    #[repr(C)]
    struct ProcessInformation {
        h_process: *mut c_void,
        h_thread: *mut c_void,
        dw_process_id: u32,
        dw_thread_id: u32,
    }

    #[repr(C)]
    struct SecurityAttributes {
        n_length: u32,
        lp_security_descriptor: *mut c_void,
        b_inherit_handle: i32,
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn StartServiceCtrlDispatcherW(table: *const ServiceTableEntryW) -> i32;
        fn RegisterServiceCtrlHandlerExW(
            service_name: *const u16,
            handler_proc: unsafe extern "system" fn(u32, u32, *mut c_void, *mut c_void) -> u32,
            context: *mut c_void,
        ) -> isize;
        fn SetServiceStatus(handle: isize, status: *const ServiceStatus) -> i32;
        fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
        fn DuplicateTokenEx(
            existing: *mut c_void,
            desired_access: u32,
            attrs: *const c_void,
            imp_level: u32,
            token_type: u32,
            new_token: *mut *mut c_void,
        ) -> i32;
        fn SetTokenInformation(
            token: *mut c_void,
            info_class: u32,
            info: *const c_void,
            info_len: u32,
        ) -> i32;
        fn CreateProcessAsUserW(
            token: *mut c_void,
            app_name: *const u16,
            cmd_line: *mut u16,
            proc_attrs: *const c_void,
            thread_attrs: *const c_void,
            inherit_handles: i32,
            creation_flags: u32,
            environment: *mut c_void,
            current_dir: *const u16,
            startup_info: *const StartupInfoW,
            proc_info: *mut ProcessInformation,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn GetLastError() -> u32;
        fn CloseHandle(h: *mut c_void) -> i32;
        fn WTSGetActiveConsoleSessionId() -> u32;
        fn CreateEventW(
            attrs: *const c_void,
            manual_reset: i32,
            initial_state: i32,
            name: *const u16,
        ) -> *mut c_void;
        fn SetEvent(h_event: *mut c_void) -> i32;
        fn WaitForSingleObject(h: *mut c_void, ms: u32) -> u32;
        fn TerminateProcess(h_process: *mut c_void, exit_code: u32) -> i32;
        fn GetExitCodeProcess(h_process: *mut c_void, exit_code: *mut u32) -> i32;
        fn CreateFileW(
            file_name: *const u16,
            desired_access: u32,
            share_mode: u32,
            security_attrs: *const SecurityAttributes,
            creation_disposition: u32,
            flags_and_attrs: u32,
            template_file: *mut c_void,
        ) -> *mut c_void;
    }

    static STATUS_HANDLE: AtomicIsize = AtomicIsize::new(0);
    static STOP_EVENT: AtomicIsize = AtomicIsize::new(0);
    static WAKE_EVENT: AtomicIsize = AtomicIsize::new(0);

    fn wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn log_svc(msg: &str) {
        let dir = shared_config_path()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData\lanlink"));
        let _ = fs::create_dir_all(&dir);
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("service.log"))
        {
            let _ = writeln!(f, "{msg}");
        }
    }

    fn set_status(state: u32, accept: u32, win32_err: u32) {
        let h = STATUS_HANDLE.load(Ordering::Acquire);
        if h == 0 {
            return;
        }
        let st = ServiceStatus {
            dw_service_type: SERVICE_WIN32_OWN_PROCESS,
            dw_current_state: state,
            dw_controls_accepted: accept,
            dw_win32_exit_code: win32_err,
            dw_service_specific_exit_code: 0,
            dw_check_point: 0,
            dw_wait_hint: if state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING {
                3000
            } else {
                0
            },
        };
        unsafe {
            SetServiceStatus(h, &st);
        }
    }

    unsafe extern "system" fn ctrl_handler(
        control: u32,
        _event_type: u32,
        _event_data: *mut c_void,
        _context: *mut c_void,
    ) -> u32 {
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                set_status(SERVICE_STOP_PENDING, 0, 0);
                let ev = STOP_EVENT.load(Ordering::Acquire) as *mut c_void;
                if !ev.is_null() {
                    SetEvent(ev);
                }
                0
            }
            SERVICE_CONTROL_SESSIONCHANGE => {
                let ev = WAKE_EVENT.load(Ordering::Acquire) as *mut c_void;
                if !ev.is_null() {
                    SetEvent(ev);
                }
                0
            }
            SERVICE_CONTROL_INTERROGATE => 0,
            _ => 0,
        }
    }

    fn open_worker_log(dir: &Path) -> *mut c_void {
        const GENERIC_WRITE: u32 = 0x4000_0000;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_WRITE: u32 = 0x0000_0002;
        const CREATE_ALWAYS: u32 = 2;
        const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
        const INVALID_HANDLE_VALUE: isize = -1;

        let path = wide(&dir.join("host.log").to_string_lossy());
        let sa = SecurityAttributes {
            n_length: std::mem::size_of::<SecurityAttributes>() as u32,
            lp_security_descriptor: null_mut(),
            b_inherit_handle: 1,
        };
        let h = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                &sa,
                CREATE_ALWAYS,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        if h as isize == INVALID_HANDLE_VALUE {
            null_mut()
        } else {
            h
        }
    }

    fn spawn_in_session(session_id: u32, exe: &Path, cfg: &Path) -> Result<*mut c_void, String> {
        let mut sys_tok: *mut c_void = null_mut();
        let mut dup_tok: *mut c_void = null_mut();
        unsafe {
            if OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut sys_tok) == 0
                || sys_tok.is_null()
            {
                return Err(format!("OpenProcessToken 失败: err={}", GetLastError()));
            }
            let ok_dup = DuplicateTokenEx(
                sys_tok,
                MAXIMUM_ALLOWED,
                null(),
                SECURITY_IDENTIFICATION,
                TOKEN_PRIMARY,
                &mut dup_tok,
            );
            CloseHandle(sys_tok);
            if ok_dup == 0 || dup_tok.is_null() {
                return Err(format!("DuplicateTokenEx 失败: err={}", GetLastError()));
            }
            if SetTokenInformation(
                dup_tok,
                TOKEN_SESSION_ID,
                (&session_id as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            ) == 0
            {
                let err = GetLastError();
                CloseHandle(dup_tok);
                return Err(format!("SetTokenInformation(SessionId={session_id}) 失败: err={err}"));
            }

            let args = worker_args(cfg)
                .into_iter()
                .map(|a| format!("\"{a}\""))
                .collect::<Vec<_>>()
                .join(" ");
            let mut cmd_w = wide(&format!("\"{}\" {args}", exe.display()));
            let mut desktop_w = wide(r"winsta0\default");
            let dir_path = exe.parent().unwrap_or_else(|| Path::new(r"C:\"));
            let dir_w = wide(&dir_path.to_string_lossy());
            let cfg_dir = cfg.parent().unwrap_or(dir_path);
            let _ = fs::create_dir_all(cfg_dir);
            let log_h = open_worker_log(cfg_dir);

            let mut si: StartupInfoW = std::mem::zeroed();
            si.cb = std::mem::size_of::<StartupInfoW>() as u32;
            si.lp_desktop = desktop_w.as_mut_ptr();
            si.dw_flags = STARTF_USESHOWWINDOW;
            si.w_show_window = SW_HIDE;
            if !log_h.is_null() {
                si.dw_flags |= STARTF_USESTDHANDLES;
                si.h_std_output = log_h;
                si.h_std_error = log_h;
            }

            let mut pi: ProcessInformation = std::mem::zeroed();
            let ok = CreateProcessAsUserW(
                dup_tok,
                null(),
                cmd_w.as_mut_ptr(),
                null(),
                null(),
                if log_h.is_null() { 0 } else { 1 },
                CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
                null_mut(),
                dir_w.as_ptr(),
                &si,
                &mut pi,
            );
            let err = GetLastError();
            CloseHandle(dup_tok);
            if !log_h.is_null() {
                CloseHandle(log_h);
            }
            if ok == 0 {
                return Err(format!("CreateProcessAsUserW 失败: err={err}"));
            }
            CloseHandle(pi.h_thread);
            Ok(pi.h_process)
        }
    }

    fn process_alive(h: *mut c_void) -> bool {
        if h.is_null() {
            return false;
        }
        let mut code = 0u32;
        unsafe { GetExitCodeProcess(h, &mut code) != 0 && code == STILL_ACTIVE }
    }

    fn kill_child(child: &mut Option<(*mut c_void, u32)>) {
        if let Some((h, _)) = child.take() {
            unsafe {
                TerminateProcess(h, 0);
                WaitForSingleObject(h, 3000);
                CloseHandle(h);
            }
        }
    }

    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
        let name_w = wide(SERVICE_NAME);
        let h_status = RegisterServiceCtrlHandlerExW(name_w.as_ptr(), ctrl_handler, null_mut());
        if h_status == 0 {
            return;
        }
        STATUS_HANDLE.store(h_status, Ordering::Release);
        set_status(SERVICE_START_PENDING, 0, 0);

        let stop_ev = CreateEventW(null(), 1, 0, null());
        let wake_ev = CreateEventW(null(), 0, 0, null());
        STOP_EVENT.store(stop_ev as isize, Ordering::Release);
        WAKE_EVENT.store(wake_ev as isize, Ordering::Release);

        set_status(
            SERVICE_RUNNING,
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE,
            0,
        );
        log_svc("LanlinkService started");

        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("lanlink-host.exe"));
        let cfg = shared_config_path();
        let mut child: Option<(*mut c_void, u32)> = None;

        loop {
            if WaitForSingleObject(stop_ev, 0) == WAIT_OBJECT_0 {
                break;
            }
            if let Some((h, _)) = child {
                if !process_alive(h) {
                    log_svc("worker exited, respawning");
                    kill_child(&mut child);
                }
            }
            let console_sid = WTSGetActiveConsoleSessionId();
            if console_sid != u32::MAX {
                let need_spawn = match child {
                    Some((_, sid)) => sid != console_sid,
                    None => true,
                };
                if need_spawn {
                    kill_child(&mut child);
                    match spawn_in_session(console_sid, &exe, &cfg) {
                        Ok(h) => {
                            log_svc(&format!("spawned worker in console session {console_sid}"));
                            child = Some((h, console_sid));
                        }
                        Err(e) => log_svc(&format!("spawn failed (session={console_sid}): {e}")),
                    }
                }
            } else if child.is_some() {
                log_svc("no active console session, stopping worker");
                kill_child(&mut child);
            }

            if WaitForSingleObject(stop_ev, 1000) == WAIT_OBJECT_0 {
                break;
            }
            let _ = WaitForSingleObject(wake_ev, 0);
        }

        kill_child(&mut child);
        log_svc("LanlinkService stopped");
        CloseHandle(stop_ev);
        CloseHandle(wake_ev);
        set_status(SERVICE_STOPPED, 0, 0);
    }

    pub fn run_service() -> Result<(), String> {
        let name_w = wide(SERVICE_NAME);
        let table = [
            ServiceTableEntryW {
                lp_service_name: name_w.as_ptr(),
                lp_service_proc: Some(service_main),
            },
            ServiceTableEntryW {
                lp_service_name: null(),
                lp_service_proc: None,
            },
        ];
        let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            Err(format!(
                "StartServiceCtrlDispatcherW 失败 (err={err})：请由 Windows 服务管理器启动 LanlinkService"
            ))
        } else {
            Ok(())
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn run_service() -> Result<(), String> {
        Err("--service 仅支持 Windows 服务模式".into())
    }
}

pub use imp::run_service;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_args_pass_shared_config() {
        let p = PathBuf::from(r"C:\ProgramData\lanlink\host.json");
        assert_eq!(
            worker_args(&p),
            vec!["--config", r"C:\ProgramData\lanlink\host.json"]
        );
    }
}
