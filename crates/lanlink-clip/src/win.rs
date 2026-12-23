//! Windows 剪贴板后端（控制端与被控端在 Windows 上共用）。
//!
//! 直接声明 `user32` / `kernel32` / `advapi32` / `shell32` 的符号，**不引 `windows-sys`**：
//! 那个 crate 在这台开发机（GNU 工具链）上会额外要求 `dlltool.exe`，
//! 而我们只需要几个函数。用到的全是 Win95/XP 时代就有的 ABI，不会变。
//! `wtsapi32.dll::WTSQueryUserToken` 使用动态加载，避免 GNU 工具链缺导入库。
//!
//! 六个要点：
//!
//! - **打开剪贴板可能失败**。别的程序（含资源管理器）会短暂持有它，
//!   错误是 `ERROR_ACCESS_DENIED`。这不是异常，重试几十毫秒就好；
//!   重试到头也只当「这次没读到」，绝不把它当成「剪贴板空了」。
//! - **失败原因要留痕**（[`WinClipboard::last_error`]）。`get_text` 的 `None`
//!   既可能是「空的」也可能是「打不开」，两者混为一谈时现场只能看到「发送 0」，
//!   查不出是哪种。
//! - **读写都用 `CF_UNICODETEXT`（13）**。ANSI 版本会在中文上按当前代码页丢字。
//! - **`SetClipboardData` 成功之后那块内存归系统所有**，不能再 `GlobalFree`；
//!   失败才要自己释放，否则每粘一次就漏一块。
//! - **服务进程（`LocalSystem`）读取交互用户剪贴板**：先尝试模拟当前活动控制台
//!   用户令牌（`WTSQueryUserToken` + `ImpersonateLoggedOnUser`），再用 `DragQueryFileW`
//!   与 `decode_dropfiles` 双重读取 `CF_HDROP`；若内核/OLE 仍拦截，则回落到以活动用户
//!   主令牌启动的 `--clip-read-helper` 无窗口短进程读取。
//! - **读失败不立刻锁死 `last_seq`**：同一 `seq` 连续失败多次后才锁定，避免 OLE
//!   延迟渲染或瞬时争用导致永久漏读。

use std::io::Write;
use std::os::raw::{c_char, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::time::Duration;

use super::{codec, ClipContent, Clipboard, MAX_IMAGE_BYTES, PNG_MAGIC};

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const GMEM_MOVEABLE: u32 = 0x0002;
const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
const DROPEFFECT_COPY: u32 = 1;
const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_UNICODE_ENVIRONMENT: u32 = 0x0000_0400;
const STARTF_USESHOWWINDOW: u32 = 0x0000_0001;
const STARTF_USESTDHANDLES: u32 = 0x0000_0100;
const SW_HIDE: u16 = 0;
const WAIT_OBJECT_0: u32 = 0;
const WAIT_TIMEOUT: u32 = 258;
const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
const DRAG_QUERY_COUNT: u32 = 0xFFFF_FFFF;

/// 同一剪贴板序号连续读取失败多少次后才锁定 `last_seq`（避免死循环空转）。
const FAILED_SEQ_MAX_RETRIES: u8 = 3;
/// `--clip-read-helper` 子进程最长等待毫秒数。
const HELPER_TIMEOUT_MS: u32 = 2000;
/// `--clip-read-helper` 标准输出最大读取字节数。
const HELPER_MAX_OUTPUT: usize = MAX_IMAGE_BYTES + 16;

#[repr(C)]
struct SecurityAttributes {
    n_length: u32,
    lp_security_descriptor: *mut c_void,
    b_inherit_handle: i32,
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

#[link(name = "user32")]
extern "system" {
    fn OpenClipboard(hwnd: *mut c_void) -> i32;
    fn CloseClipboard() -> i32;
    fn EmptyClipboard() -> i32;
    fn SetClipboardData(format: u32, mem: *mut c_void) -> *mut c_void;
    fn GetClipboardData(format: u32) -> *mut c_void;
    fn IsClipboardFormatAvailable(format: u32) -> i32;
    fn GetClipboardSequenceNumber() -> u32;
    fn RegisterClipboardFormatW(name: *const u16) -> u32;
    fn OpenInputDesktop(dw_flags: u32, f_inherit: i32, dw_desired_access: u32) -> *mut c_void;
    fn SetThreadDesktop(h_desktop: *mut c_void) -> i32;
    fn CloseDesktop(h_desktop: *mut c_void) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
    fn GlobalLock(h: *mut c_void) -> *mut c_void;
    fn GlobalUnlock(h: *mut c_void) -> i32;
    fn GlobalSize(h: *mut c_void) -> usize;
    fn GlobalFree(h: *mut c_void) -> *mut c_void;
    fn GetLastError() -> u32;
    fn WTSGetActiveConsoleSessionId() -> u32;
    fn LoadLibraryA(lib_file_name: *const c_char) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, proc_name: *const c_char) -> *mut c_void;
    fn CloseHandle(h: *mut c_void) -> i32;
    fn CreatePipe(
        h_read_pipe: *mut *mut c_void,
        h_write_pipe: *mut *mut c_void,
        lp_pipe_attributes: *const SecurityAttributes,
        n_size: u32,
    ) -> i32;
    fn SetHandleInformation(h_object: *mut c_void, dw_mask: u32, dw_flags: u32) -> i32;
    fn ReadFile(
        h_file: *mut c_void,
        lp_buffer: *mut c_void,
        n_number_of_bytes_to_read: u32,
        lp_number_of_bytes_read: *mut u32,
        lp_overlapped: *mut c_void,
    ) -> i32;
    fn WaitForSingleObject(h: *mut c_void, ms: u32) -> u32;
    fn TerminateProcess(h_process: *mut c_void, exit_code: u32) -> i32;
    fn GetExitCodeProcess(h_process: *mut c_void, exit_code: *mut u32) -> i32;
    fn GetStdHandle(n_std_handle: u32) -> *mut c_void;
    fn GetTickCount64() -> u64;
}

#[link(name = "advapi32")]
extern "system" {
    fn ImpersonateLoggedOnUser(h_token: *mut c_void) -> i32;
    fn RevertToSelf() -> i32;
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

#[link(name = "shell32")]
extern "system" {
    fn DragQueryFileW(h_drop: *mut c_void, i_file: u32, lpsz_file: *mut u16, cch: u32) -> u32;
}

type WtsQueryUserTokenFn = unsafe extern "system" fn(u32, *mut *mut c_void) -> i32;

/// 动态加载 `wtsapi32.dll::WTSQueryUserToken`，避免 GNU 工具链要求 `libwtsapi32.a`。
fn load_wts_query_user_token() -> Option<WtsQueryUserTokenFn> {
    static FN: std::sync::OnceLock<Option<WtsQueryUserTokenFn>> = std::sync::OnceLock::new();
    *FN.get_or_init(|| unsafe {
        let hmod = LoadLibraryA(b"wtsapi32.dll\0".as_ptr() as *const c_char);
        if hmod.is_null() {
            return None;
        }
        let proc = GetProcAddress(hmod, b"WTSQueryUserToken\0".as_ptr() as *const c_char);
        if proc.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, WtsQueryUserTokenFn>(proc))
    })
}

/// 获取当前活动控制台会话的用户主令牌；普通用户进程无权限调用时返回 `None`。
fn query_active_user_token() -> Option<*mut c_void> {
    let sid = unsafe { WTSGetActiveConsoleSessionId() };
    if sid == u32::MAX {
        return None;
    }
    let query_fn = load_wts_query_user_token()?;
    let mut tok: *mut c_void = null_mut();
    let ok = unsafe { query_fn(sid, &mut tok) };
    if ok != 0 && !tok.is_null() {
        Some(tok)
    } else {
        None
    }
}

/// 活动交互用户令牌模拟守卫：退出作用域自动 `RevertToSelf` 并关闭令牌句柄。
struct UserImpersonationGuard {
    tok: *mut c_void,
}

impl UserImpersonationGuard {
    fn try_acquire() -> Option<Self> {
        let tok = query_active_user_token()?;
        let ok = unsafe { ImpersonateLoggedOnUser(tok) };
        if ok != 0 {
            Some(Self { tok })
        } else {
            unsafe { CloseHandle(tok) };
            None
        }
    }
}

impl Drop for UserImpersonationGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = RevertToSelf();
            CloseHandle(self.tok);
        }
    }
}

/// 在活动交互用户上下文下执行闭包（若当前进程是 `LocalSystem` 服务且存在登录用户）。
/// 普通用户进程调用时直接执行 `f()`，零副作用。
pub fn with_active_user_impersonation<R>(f: impl FnOnce() -> R) -> R {
    let _guard = UserImpersonationGuard::try_acquire();
    f()
}

/// 将当前线程切到系统活跃的输入桌面（例如 `WinSta0\Default` 或锁屏桌面），
/// 否则 `LanlinkService`（`LocalSystem`）后台工作线程可能打不开交互式用户剪贴板。
fn sync_thread_to_input_desktop() {
    unsafe {
        let h = OpenInputDesktop(0, 0, MAXIMUM_ALLOWED);
        if !h.is_null() {
            let _ = SetThreadDesktop(h);
            CloseDesktop(h);
        }
    }
}

fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_os_nul(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn register_format(name: &str) -> u32 {
    let w = wide_nul(name);
    unsafe { RegisterClipboardFormatW(w.as_ptr()) }
}

unsafe fn set_global_bytes(format: u32, data: &[u8]) -> Result<(), String> {
    let h = GlobalAlloc(GMEM_MOVEABLE, data.len());
    if h.is_null() {
        return Err("GlobalAlloc 失败".to_string());
    }
    let p = GlobalLock(h) as *mut u8;
    if p.is_null() {
        GlobalFree(h);
        return Err("GlobalLock 失败".to_string());
    }
    std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
    GlobalUnlock(h);
    if SetClipboardData(format, h).is_null() {
        GlobalFree(h);
        return Err(format!("SetClipboardData(format={format}) 失败（可能被其他程序占用）"));
    }
    Ok(())
}

/// 从已打开的剪贴板读取全局内存格式数据；返回 `Err((err_code, detail))` 保留失败原因。
unsafe fn read_global_bytes_checked(
    format: u32,
    max_bytes: usize,
) -> Result<Vec<u8>, (u32, &'static str)> {
    let h = GetClipboardData(format);
    if h.is_null() {
        return Err((GetLastError(), "GetClipboardData 返回 NULL"));
    }
    let bytes = GlobalSize(h);
    if bytes == 0 {
        return Err((GetLastError(), "GlobalSize 返回 0"));
    }
    if bytes > max_bytes {
        return Err((0, "剪贴板格式数据超过上限"));
    }
    let p = GlobalLock(h) as *const u8;
    if p.is_null() {
        return Err((GetLastError(), "GlobalLock 返回 NULL"));
    }
    let data = std::slice::from_raw_parts(p, bytes).to_vec();
    GlobalUnlock(h);
    Ok(data)
}

/// 使用 `shell32::DragQueryFileW` 从 `CF_HDROP` 句柄读取文件路径列表。
unsafe fn read_hdrop_via_shell(h_drop: *mut c_void) -> Vec<PathBuf> {
    let count = DragQueryFileW(h_drop, DRAG_QUERY_COUNT, null_mut(), 0);
    if count == 0 || count > 10_000 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        let len = DragQueryFileW(h_drop, i, null_mut(), 0);
        if len == 0 || len > 32_768 {
            continue;
        }
        let mut buf = vec![0u16; len as usize + 1];
        let got = DragQueryFileW(h_drop, i, buf.as_mut_ptr(), buf.len() as u32);
        if got > 0 {
            let s = String::from_utf16_lossy(&buf[..got as usize]);
            if !s.is_empty() {
                out.push(PathBuf::from(s));
            }
        }
    }
    out
}

/// 读取一次剪贴板内容的三态结果：区分「真的空」和「格式在但读取失败」。
enum ReadOutcome {
    Content(ClipContent),
    Empty,
    Failed {
        format: &'static str,
        err: u32,
        detail: &'static str,
    },
}

/// 打开剪贴板的重试次数与间隔。总共约 100ms —— 再久就属于「对方卡死」，
/// 不该拖住会话（这段跑在 tokio 任务里，`sleep` 是真的占着一个 worker 线程）。
const OPEN_RETRIES: u32 = 10;
const OPEN_RETRY_GAP: Duration = Duration::from_millis(10);

/// Win32 错误码 → 人话。只覆盖这条路上真会遇到的几个。
fn err_hint(code: u32) -> &'static str {
    match code {
        5 => "拒绝访问：剪贴板被别的程序长期占着，或被会话策略拦下",
        6 | 1400 => "句柄无效",
        0 => "没有错误码（调用没设 LastError）",
        _ => "未收录的错误码",
    }
}

/// 判断同一剪贴板序号连续失败是否应锁定 `last_seq`（避免每拍空转重试）。
/// 前 `max_retries - 1` 次返回 `false`（允许下一拍继续重试），达到阈值返回 `true`。
fn should_latch_failed_seq(state: &mut Option<(u32, u8)>, seq: u32, max_retries: u8) -> bool {
    let limit = max_retries.max(1);
    match state {
        Some((prev, count)) if *prev == seq => {
            *count = count.saturating_add(1);
            *count >= limit
        }
        _ => {
            *state = Some((seq, 1));
            1 >= limit
        }
    }
}

/// `--clip-read-helper` 管道协议编码：`T`=UTF-8 文本，`I`=PNG 字节，`F`=`\0` 分隔的 UTF-8 路径。
pub fn encode_helper_content(content: &ClipContent) -> Vec<u8> {
    let mut out = Vec::new();
    match content {
        ClipContent::Text(t) => {
            out.push(b'T');
            out.extend_from_slice(t.as_bytes());
        }
        ClipContent::ImagePng(png) => {
            out.push(b'I');
            out.extend_from_slice(png);
        }
        ClipContent::Files(paths) => {
            out.push(b'F');
            for (i, p) in paths.iter().enumerate() {
                if i > 0 {
                    out.push(0);
                }
                out.extend_from_slice(p.to_string_lossy().as_bytes());
            }
        }
    }
    out
}

/// `--clip-read-helper` 管道协议解码。
pub fn decode_helper_content(buf: &[u8]) -> Option<ClipContent> {
    let (&tag, rest) = buf.split_first()?;
    match tag {
        b'T' => {
            let s = std::str::from_utf8(rest).ok()?;
            if s.is_empty() {
                None
            } else {
                Some(ClipContent::Text(s.to_string()))
            }
        }
        b'I' => {
            if rest.is_empty() || rest.len() > MAX_IMAGE_BYTES || !rest.starts_with(PNG_MAGIC) {
                None
            } else {
                Some(ClipContent::ImagePng(rest.to_vec()))
            }
        }
        b'F' => {
            if rest.is_empty() {
                return None;
            }
            let mut paths = Vec::new();
            for part in rest.split(|&b| b == 0) {
                if part.is_empty() {
                    continue;
                }
                let s = std::str::from_utf8(part).ok()?;
                paths.push(PathBuf::from(s));
            }
            if paths.is_empty() {
                None
            } else {
                Some(ClipContent::Files(paths))
            }
        }
        _ => None,
    }
}

/// 在已登录的交互用户进程中运行一次剪贴板读取，并将编码结果写到 stdout 后退出。
///
/// 由 `LocalSystem` 服务在模拟读 `CF_HDROP` / OLE 延迟渲染仍失败时按需拉起；
/// 禁止递归拉起子进程（`allow_helper = false`）。
pub fn run_clip_read_helper() -> i32 {
    let mut c = WinClipboard::new();
    c.allow_helper = false;
    if let Some(content) = c.read_content_direct() {
        let encoded = encode_helper_content(&content);
        let h_out = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
        if !h_out.is_null() && h_out as isize != -1 {
            let mut stdout = std::io::stdout();
            let _ = stdout.write_all(&encoded);
            let _ = stdout.flush();
        }
    }
    0
}

pub struct WinClipboard {
    /// 最近一次失败的完整描述；成功一次就清空。
    last_error: Option<String>,
    /// 最近一次成功读/写（或失败达上限）后观测到的剪贴板序号，用于零锁跳过无变化轮询。
    last_seq: Option<u32>,
    /// 记录某个序号连续读取失败的次数。
    failed_seq: Option<(u32, u8)>,
    png_fmt: u32,
    drop_effect_fmt: u32,
    /// 是否允许在服务态读取失败时回落到 `--clip-read-helper` 用户态短进程。
    allow_helper: bool,
}

impl WinClipboard {
    pub fn new() -> Self {
        Self {
            last_error: None,
            last_seq: None,
            failed_seq: None,
            png_fmt: register_format("PNG"),
            drop_effect_fmt: register_format("Preferred DropEffect"),
            allow_helper: true,
        }
    }

    /// 记下 Win32 错误码并翻译成一句话。
    ///
    /// 错误码必须**在失败那一刻**取：中间只要睡一觉/调别的 API，`GetLastError`
    /// 就被覆盖成 0（第一次跑出来就是「Win32 错误 0：没有错误码」）。
    fn note_open_failure(&mut self, code: u32) {
        self.last_error =
            Some(format!("OpenClipboard 失败（Win32 错误 {code}：{}）", err_hint(code)));
    }

    /// 反复试 `OpenClipboard`，成功就执行 `f` 并关掉。失败回传最后一次的错误码。
    fn open_and<T>(f: impl FnOnce() -> T) -> Result<T, u32> {
        sync_thread_to_input_desktop();
        let mut last = 0u32;
        for i in 0..OPEN_RETRIES {
            if unsafe { OpenClipboard(null_mut()) } != 0 {
                let out = f();
                unsafe { CloseClipboard() };
                return Ok(out);
            }
            last = unsafe { GetLastError() };
            if i + 1 < OPEN_RETRIES {
                std::thread::sleep(OPEN_RETRY_GAP);
            }
        }
        Err(last)
    }

    /// 拿剪贴板锁后执行 `f`；失败时留痕。
    fn with_open<T>(&mut self, f: impl FnOnce() -> T) -> Option<T> {
        match Self::open_and(f) {
            Ok(v) => {
                // 成功即清空：`last_error` 表达「现在这一次怎么样」，不是历史。
                self.last_error = None;
                Some(v)
            }
            Err(code) => {
                self.note_open_failure(code);
                None
            }
        }
    }

    fn update_seq(&mut self) {
        let seq = unsafe { GetClipboardSequenceNumber() };
        if seq != 0 {
            self.last_seq = Some(seq);
        }
    }

    fn read_content_locked(png_fmt: u32) -> ReadOutcome {
        let mut first_failure: Option<(&'static str, u32, &'static str)> = None;
        let mut note_fail = |format: &'static str, err: u32, detail: &'static str| {
            if first_failure.is_none() {
                first_failure = Some((format, err, detail));
            }
        };

        unsafe {
            // 优先级：文件列表 > PNG 图片 > DIB 位图 > Unicode 文本。
            if IsClipboardFormatAvailable(CF_HDROP) != 0 {
                let h = GetClipboardData(CF_HDROP);
                if h.is_null() {
                    note_fail("CF_HDROP", GetLastError(), "GetClipboardData(CF_HDROP) 返回 NULL");
                } else {
                    let mut paths = read_hdrop_via_shell(h);
                    if paths.is_empty() {
                        match read_global_bytes_checked(CF_HDROP, 16 * 1024 * 1024) {
                            Ok(raw) => paths = codec::decode_dropfiles(&raw),
                            Err((err, detail)) => note_fail("CF_HDROP", err, detail),
                        }
                    }
                    if !paths.is_empty() {
                        let existing: Vec<PathBuf> =
                            paths.into_iter().filter(|p| p.exists()).collect();
                        if !existing.is_empty() {
                            return ReadOutcome::Content(ClipContent::Files(existing));
                        }
                        note_fail("CF_HDROP", 0, "CF_HDROP 解码出路径但全部不存在或当前账户无权访问");
                    } else {
                        note_fail("CF_HDROP", 0, "CF_HDROP 句柄非空但未解析出任何路径");
                    }
                }
            }
            if png_fmt != 0 && IsClipboardFormatAvailable(png_fmt) != 0 {
                match read_global_bytes_checked(png_fmt, MAX_IMAGE_BYTES) {
                    Ok(png) if png.starts_with(PNG_MAGIC) => {
                        return ReadOutcome::Content(ClipContent::ImagePng(png));
                    }
                    Ok(_) => note_fail("PNG", 0, "PNG 格式内容缺少有效魔数"),
                    Err((err, detail)) => note_fail("PNG", err, detail),
                }
            }
            if IsClipboardFormatAvailable(CF_DIB) != 0 {
                match read_global_bytes_checked(CF_DIB, MAX_IMAGE_BYTES * 4) {
                    Ok(dib) => match codec::dib_to_png(&dib) {
                        Ok(png) if png.len() <= MAX_IMAGE_BYTES => {
                            return ReadOutcome::Content(ClipContent::ImagePng(png));
                        }
                        Ok(_) => note_fail("CF_DIB", 0, "DIB 转 PNG 超过上限"),
                        Err(_) => note_fail("CF_DIB", 0, "DIB 转 PNG 失败"),
                    },
                    Err((err, detail)) => note_fail("CF_DIB", err, detail),
                }
            }
            if IsClipboardFormatAvailable(CF_UNICODETEXT) != 0 {
                let h = GetClipboardData(CF_UNICODETEXT);
                if h.is_null() {
                    note_fail(
                        "CF_UNICODETEXT",
                        GetLastError(),
                        "GetClipboardData(CF_UNICODETEXT) 返回 NULL",
                    );
                } else {
                    let p = GlobalLock(h) as *const u16;
                    if p.is_null() {
                        note_fail("CF_UNICODETEXT", GetLastError(), "GlobalLock 返回 NULL");
                    } else {
                        let bytes = GlobalSize(h);
                        let cap = bytes / std::mem::size_of::<u16>();
                        let mut len = 0usize;
                        while len < cap {
                            if *p.add(len) == 0 {
                                break;
                            }
                            len += 1;
                        }
                        let out = if len > 0 {
                            String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
                        } else {
                            String::new()
                        };
                        GlobalUnlock(h);
                        if !out.is_empty() {
                            return ReadOutcome::Content(ClipContent::Text(out));
                        }
                    }
                }
            }
        }

        match first_failure {
            Some((format, err, detail)) => ReadOutcome::Failed { format, err, detail },
            None => ReadOutcome::Empty,
        }
    }

    /// 在活动交互用户模拟上下文下直接读取一次剪贴板（供 `--clip-read-helper` 和主路径共用）。
    fn read_content_with_impersonation(&mut self) -> Option<ReadOutcome> {
        let png_fmt = self.png_fmt;
        with_active_user_impersonation(|| self.with_open(|| Self::read_content_locked(png_fmt)))
    }

    /// 不走子进程兜底，直接读取剪贴板内容。
    fn read_content_direct(&mut self) -> Option<ClipContent> {
        match self.read_content_with_impersonation() {
            Some(ReadOutcome::Content(c)) => Some(c),
            Some(ReadOutcome::Failed { format, err, detail }) => {
                self.last_error = Some(format!(
                    "读取剪贴板格式 {format} 失败（Win32 错误 {err}：{detail}）"
                ));
                None
            }
            Some(ReadOutcome::Empty) | None => None,
        }
    }

    /// 仅在 `LocalSystem` 服务上下文（能取到活动用户令牌）且直接/模拟读取失败时，
    /// 以交互用户主令牌启动 `--clip-read-helper` 无窗口短进程读一次剪贴板。
    fn try_read_via_user_helper(&mut self) -> Option<ClipContent> {
        if !self.allow_helper {
            return None;
        }
        let tok = query_active_user_token()?;
        let exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(_) => {
                unsafe { CloseHandle(tok) };
                return None;
            }
        };

        let mut read_pipe: *mut c_void = null_mut();
        let mut write_pipe: *mut c_void = null_mut();
        let sa = SecurityAttributes {
            n_length: std::mem::size_of::<SecurityAttributes>() as u32,
            lp_security_descriptor: null_mut(),
            b_inherit_handle: 1,
        };
        if unsafe { CreatePipe(&mut read_pipe, &mut write_pipe, &sa, 0) } == 0 {
            unsafe { CloseHandle(tok) };
            return None;
        }
        // 父进程读端禁止继承，避免子进程误持有读端导致 EOF 阻塞。
        unsafe {
            SetHandleInformation(read_pipe, HANDLE_FLAG_INHERIT, 0);
        }

        let mut cmd_w = wide_nul(&format!("\"{}\" --clip-read-helper", exe.display()));
        let mut desktop_w = wide_nul(r"winsta0\default");
        let dir_w = exe
            .parent()
            .map(|d| wide_os_nul(d.as_os_str()))
            .unwrap_or_else(|| wide_nul(r"C:\"));

        let mut si: StartupInfoW = unsafe { std::mem::zeroed() };
        si.cb = std::mem::size_of::<StartupInfoW>() as u32;
        si.lp_desktop = desktop_w.as_mut_ptr();
        si.dw_flags = STARTF_USESHOWWINDOW | STARTF_USESTDHANDLES;
        si.w_show_window = SW_HIDE;
        si.h_std_output = write_pipe;
        si.h_std_error = null_mut();
        si.h_std_input = null_mut();

        let mut pi: ProcessInformation = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            CreateProcessAsUserW(
                tok,
                null(),
                cmd_w.as_mut_ptr(),
                null(),
                null(),
                1,
                CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
                null_mut(),
                dir_w.as_ptr(),
                &si,
                &mut pi,
            )
        };
        let spawn_err = if ok == 0 { unsafe { GetLastError() } } else { 0 };
        // 父进程必须立刻关闭写端，否则 ReadFile 永远等不到 EOF。
        unsafe {
            CloseHandle(write_pipe);
            CloseHandle(tok);
        }
        if ok == 0 {
            unsafe { CloseHandle(read_pipe) };
            tracing::warn!(err = spawn_err, "启动剪贴板读取辅助进程失败");
            return None;
        }
        unsafe { CloseHandle(pi.h_thread) };

        let deadline = unsafe { GetTickCount64() } + HELPER_TIMEOUT_MS as u64;
        let mut out = Vec::new();
        let mut buf = [0u8; 64 * 1024];
        let mut overflow = false;
        loop {
            let mut got = 0u32;
            let r = unsafe {
                ReadFile(
                    read_pipe,
                    buf.as_mut_ptr() as *mut c_void,
                    buf.len() as u32,
                    &mut got,
                    null_mut(),
                )
            };
            if r == 0 || got == 0 {
                break;
            }
            if out.len().saturating_add(got as usize) > HELPER_MAX_OUTPUT {
                overflow = true;
                break;
            }
            out.extend_from_slice(&buf[..got as usize]);
            if unsafe { GetTickCount64() } >= deadline {
                break;
            }
        }
        unsafe { CloseHandle(read_pipe) };

        let now = unsafe { GetTickCount64() };
        let wait_ms = deadline.saturating_sub(now).min(HELPER_TIMEOUT_MS as u64) as u32;
        let w = unsafe { WaitForSingleObject(pi.h_process, wait_ms) };
        if w == WAIT_TIMEOUT {
            unsafe {
                TerminateProcess(pi.h_process, 1);
                WaitForSingleObject(pi.h_process, 500);
            }
        }
        let mut exit_code = 1u32;
        if w == WAIT_OBJECT_0 {
            let _ = unsafe { GetExitCodeProcess(pi.h_process, &mut exit_code) };
        }
        unsafe { CloseHandle(pi.h_process) };

        if overflow || exit_code != 0 || out.is_empty() {
            return None;
        }
        let decoded = decode_helper_content(&out);
        if decoded.is_some() {
            tracing::info!(
                bytes = out.len(),
                "已通过交互用户辅助进程读取剪贴板"
            );
        }
        decoded
    }

    fn poll_content_inner(&mut self, force: bool) -> Option<ClipContent> {
        sync_thread_to_input_desktop();
        let seq = unsafe { GetClipboardSequenceNumber() };
        if !force && seq != 0 && self.last_seq == Some(seq) {
            return None;
        }

        match self.read_content_with_impersonation() {
            Some(ReadOutcome::Content(c)) => {
                self.failed_seq = None;
                self.last_error = None;
                self.update_seq();
                Some(c)
            }
            Some(ReadOutcome::Empty) => {
                self.failed_seq = None;
                self.last_error = None;
                self.update_seq();
                None
            }
            Some(ReadOutcome::Failed { format, err, detail }) => {
                if let Some(c) = self.try_read_via_user_helper() {
                    self.failed_seq = None;
                    self.last_error = None;
                    self.update_seq();
                    return Some(c);
                }
                let is_first = !matches!(self.failed_seq, Some((s, _)) if s == seq && seq != 0);
                let msg = format!(
                    "读取剪贴板格式 {format} 失败（Win32 错误 {err}：{detail}）"
                );
                if is_first {
                    tracing::warn!(format, err, detail, seq, "读取 Windows 剪贴板格式失败");
                }
                self.last_error = Some(msg);
                if seq != 0 && should_latch_failed_seq(&mut self.failed_seq, seq, FAILED_SEQ_MAX_RETRIES) {
                    self.last_seq = Some(seq);
                }
                None
            }
            None => {
                // OpenClipboard 本身失败：尝试用户态兜底进程（仅服务态生效），否则下拍重试，绝不锁死 seq。
                if let Some(c) = self.try_read_via_user_helper() {
                    self.failed_seq = None;
                    self.last_error = None;
                    self.update_seq();
                    return Some(c);
                }
                None
            }
        }
    }
}

impl Default for WinClipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl Clipboard for WinClipboard {
    fn name(&self) -> &'static str {
        "win32"
    }

    /// 平台支持（Windows 一定有剪贴板 API）。
    /// **「现在能不能用」必须看 [`Clipboard::probe`]** —— 这里恒为真，
    /// 因为 `available` 只回答「这个平台有没有这条路」。
    fn available(&self) -> bool {
        true
    }

    fn probe(&mut self) -> Result<(), String> {
        // 只开一次就关：探的是「现在能不能进剪贴板」，不碰里面的内容。
        match with_active_user_impersonation(|| self.with_open(|| ())) {
            Some(()) => Ok(()),
            None => Err(self
                .last_error
                .clone()
                .unwrap_or_else(|| "打不开剪贴板（原因未知）".to_string())),
        }
    }

    fn last_error(&self) -> Option<String> {
        self.last_error.clone()
    }

    fn get_text(&mut self) -> Option<String> {
        with_active_user_impersonation(|| {
            self.with_open(|| {
                if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } == 0 {
                    return None;
                }
                let h = unsafe { GetClipboardData(CF_UNICODETEXT) };
                if h.is_null() {
                    return None;
                }
                let p = unsafe { GlobalLock(h) } as *const u16;
                if p.is_null() {
                    return None;
                }
                // 用 GlobalSize 兜住边界：绝不指望那块内存一定以 NUL 结尾。
                let bytes = unsafe { GlobalSize(h) };
                let cap = bytes / std::mem::size_of::<u16>();
                let mut out = String::new();
                if cap > 0 {
                    let mut len = 0usize;
                    while len < cap {
                        let c = unsafe { *p.add(len) };
                        if c == 0 {
                            break;
                        }
                        len += 1;
                    }
                    let units = unsafe { std::slice::from_raw_parts(p, len) };
                    out = String::from_utf16_lossy(units);
                }
                unsafe { GlobalUnlock(h) };
                if out.is_empty() {
                    None
                } else {
                    Some(out)
                }
            })
            .flatten()
        })
    }

    fn set_text(&mut self, text: &str) -> Result<(), String> {
        // 结尾那个 NUL 是 CF_UNICODETEXT 的硬性要求。
        let units = wide_nul(text);
        let bytes = unsafe {
            std::slice::from_raw_parts(
                units.as_ptr() as *const u8,
                units.len() * std::mem::size_of::<u16>(),
            )
        };

        let ok = with_active_user_impersonation(|| {
            self.with_open(|| {
                if unsafe { EmptyClipboard() } == 0 {
                    return Err("EmptyClipboard 失败".to_string());
                }
                unsafe { set_global_bytes(CF_UNICODETEXT, bytes) }
            })
        });

        match ok {
            Some(Ok(())) => {
                self.failed_seq = None;
                self.update_seq();
                Ok(())
            }
            Some(Err(e)) => Err(e),
            None => Err(self
                .last_error
                .clone()
                .unwrap_or_else(|| "打不开剪贴板（原因未知）".to_string())),
        }
    }

    fn get_content(&mut self) -> Option<ClipContent> {
        self.poll_content_inner(true)
    }

    fn poll_content(&mut self, force: bool) -> Option<ClipContent> {
        self.poll_content_inner(force)
    }

    fn set_image_png(&mut self, png: &[u8]) -> Result<(), String> {
        if !png.starts_with(PNG_MAGIC) {
            return Err("不是有效的 PNG 图片".to_string());
        }
        let dib = codec::png_to_dib(png)?;
        let png_fmt = self.png_fmt;
        let ok = with_active_user_impersonation(|| {
            self.with_open(|| {
                if unsafe { EmptyClipboard() } == 0 {
                    return Err("EmptyClipboard 失败".to_string());
                }
                unsafe {
                    set_global_bytes(CF_DIB, &dib)?;
                    if png_fmt != 0 {
                        // 同时提供原始 PNG 格式，支持透明度与无损粘贴。
                        let _ = set_global_bytes(png_fmt, png);
                    }
                }
                Ok(())
            })
        });
        match ok {
            Some(Ok(())) => {
                self.failed_seq = None;
                self.update_seq();
                Ok(())
            }
            Some(Err(e)) => Err(e),
            None => Err(self
                .last_error
                .clone()
                .unwrap_or_else(|| "打不开剪贴板（原因未知）".to_string())),
        }
    }

    fn set_files(&mut self, paths: &[PathBuf]) -> Result<(), String> {
        if paths.is_empty() {
            return Err("文件列表为空".to_string());
        }
        let drop = codec::encode_dropfiles(paths);
        let drop_effect_fmt = self.drop_effect_fmt;
        let ok = with_active_user_impersonation(|| {
            self.with_open(|| {
                if unsafe { EmptyClipboard() } == 0 {
                    return Err("EmptyClipboard 失败".to_string());
                }
                unsafe {
                    set_global_bytes(CF_HDROP, &drop)?;
                    if drop_effect_fmt != 0 {
                        let _ = set_global_bytes(drop_effect_fmt, &DROPEFFECT_COPY.to_le_bytes());
                    }
                }
                Ok(())
            })
        });
        match ok {
            Some(Ok(())) => {
                self.failed_seq = None;
                self.update_seq();
                Ok(())
            }
            Some(Err(e)) => Err(e),
            None => Err(self
                .last_error
                .clone()
                .unwrap_or_else(|| "打不开剪贴板（原因未知）".to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn real_clipboard_tests_enabled() -> bool {
        std::env::var("LANLINK_CLIPBOARD_TESTS").map(|v| v == "1").unwrap_or(false)
    }

    #[test]
    fn helper_wire_codec_roundtrip() {
        let text = ClipContent::Text("hello 中文\r\n第二行".to_string());
        assert_eq!(decode_helper_content(&encode_helper_content(&text)), Some(text));

        let mut png = PNG_MAGIC.to_vec();
        png.extend_from_slice(&[1, 2, 3, 4, 5]);
        let img = ClipContent::ImagePng(png);
        assert_eq!(decode_helper_content(&encode_helper_content(&img)), Some(img));

        let files = ClipContent::Files(vec![
            PathBuf::from(r"C:\Temp\测试文件.txt"),
            PathBuf::from(r"D:\dir\sub\a.bin"),
        ]);
        assert_eq!(decode_helper_content(&encode_helper_content(&files)), Some(files));

        assert_eq!(decode_helper_content(&[]), None);
        assert_eq!(decode_helper_content(b"Xabc"), None);
        assert_eq!(decode_helper_content(b"T"), None);
        assert_eq!(decode_helper_content(b"Ibad"), None);
        assert_eq!(decode_helper_content(b"F"), None);
    }

    #[test]
    fn failed_seq_retries_before_latching() {
        let mut state = None;
        assert!(!should_latch_failed_seq(&mut state, 10, 3));
        assert!(!should_latch_failed_seq(&mut state, 10, 3));
        assert!(should_latch_failed_seq(&mut state, 10, 3));
        // 新序号必须重新计数，不能被上一个序号污染。
        assert!(!should_latch_failed_seq(&mut state, 11, 3));
        assert!(!should_latch_failed_seq(&mut state, 11, 3));
        assert!(should_latch_failed_seq(&mut state, 11, 3));
    }

    #[test]
    fn win32_roundtrip_and_restore() {
        if !real_clipboard_tests_enabled() {
            eprintln!("跳过真剪贴板测试（默认关闭；LANLINK_CLIPBOARD_TESTS=1 才跑）");
            return;
        }
        let mut c = WinClipboard::new();
        if let Err(why) = c.probe() {
            eprintln!("跳过：本机剪贴板现在打不开 —— {why}");
            return;
        }
        let Some(before) = c.get_text() else {
            eprintln!("剪贴板当前不是文本（或为空），跳过：本测试不碰非文本剪贴板");
            return;
        };

        let marker = "lanlink-clip 自测 🚀 中文换行\n第二行";
        c.set_text(marker).expect("写入剪贴板失败");
        assert_eq!(
            c.get_text().as_deref(),
            Some(marker),
            "读回来的内容与写进去的不一致（UTF-16 转换或长度算错了？）"
        );

        let tmp = std::env::temp_dir().join(format!("lanlink_clip_rt_{}.txt", std::process::id()));
        std::fs::write(&tmp, b"rt").expect("创建临时测试文件失败");
        c.set_files(std::slice::from_ref(&tmp)).expect("写入 CF_HDROP 失败");
        let got_files = c.get_content();
        let _ = std::fs::remove_file(&tmp);
        // 清理前验证路径匹配（get_content 会过滤 exists，上面删前已读完）。
        assert_eq!(got_files, Some(ClipContent::Files(vec![tmp])));

        c.set_text(&before).expect("还原剪贴板失败");
        assert_eq!(c.get_text().as_deref(), Some(before.as_str()), "还原后内容不一致");
    }

    #[test]
    fn probe_agrees_with_reality() {
        if !real_clipboard_tests_enabled() {
            eprintln!("跳过真剪贴板测试（默认关闭；LANLINK_CLIPBOARD_TESTS=1 才跑）");
            return;
        }
        let mut c = WinClipboard::new();
        match c.probe() {
            Ok(()) => {
                assert!(c.last_error().is_none(), "probe 成功却留着错误：{:?}", c.last_error());
                let _ = c.get_text();
                assert!(
                    c.last_error().is_none(),
                    "拿到剪贴板之后读文本仍报错：{:?}",
                    c.last_error()
                );
            }
            Err(why) => {
                assert!(!why.is_empty(), "失败必须给出原因，不能是空串");
                assert!(
                    c.last_error().is_some(),
                    "probe 失败时 last_error 必须留痕，否则现场还是查不出原因"
                );
                eprintln!("本机剪贴板不可用，原因：{why}");
            }
        }
    }

    #[test]
    fn err_hint_covers_access_denied() {
        assert!(err_hint(5).contains("拒绝访问"));
        assert!(err_hint(0).contains("没有错误码"));
        assert_eq!(err_hint(1234), "未收录的错误码");
    }

    #[test]
    fn failure_reason_keeps_the_win32_code() {
        let mut c = WinClipboard::new();
        c.note_open_failure(5);
        let msg = c.last_error().expect("留痕失败");
        assert!(msg.contains("错误 5"), "错误码丢了：{msg}");
        assert!(msg.contains("拒绝访问"), "没翻译成原因：{msg}");

        c.last_error = None;
        if real_clipboard_tests_enabled() && c.probe().is_ok() {
            assert!(c.last_error().is_none(), "probe 成功后仍留着错误");
        }
    }
}
