//! Windows 原生桌面采集（GDI BitBlt）+ 内置 OpenH264 编码。
//!
//! 仅在 `windows` 且启用 `builtin-h264` 特性时编译：
//! - 零外部 `ffmpeg.exe` 依赖，无需任何额外 Win32 crate，直接 FFI 调 `user32` / `gdi32`。
//! - `CreateDIBSection` 分配 top-down 32-bit BGRA 缓冲，`BitBlt` / `StretchBlt` 抓取桌面。
//! - 复用单一 `YUVBuffer` 将 BGRA 转 I420，再由 Cisco OpenH264 编成 Baseline Annex-B H.264 AU。

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Level, Profile,
    RateControlMode, SpsPpsStrategy, UsageType,
};
use openh264::formats::YUVSource;
use openh264::OpenH264API;
use tokio::sync::mpsc;

use crate::annexb;
use crate::ffmpeg::{self, CaptureOptions};
use crate::source::Au;
use crate::MediaError;

const SM_CXSCREEN: i32 = 0;
const SM_CYSCREEN: i32 = 1;
const BI_RGB: u32 = 0;
const DIB_RGB_COLORS: u32 = 0;
const SRCCOPY: u32 = 0x00CC_0020;
const CAPTUREBLT: u32 = 0x4000_0000;
const COLORONCOLOR: i32 = 3;

#[repr(C)]
struct BitmapInfoHeader {
    bi_size: u32,
    bi_width: i32,
    bi_height: i32,
    bi_planes: u16,
    bi_bit_count: u16,
    bi_compression: u32,
    bi_size_image: u32,
    bi_x_pels_per_meter: i32,
    bi_y_pels_per_meter: i32,
    bi_clr_used: u32,
    bi_clr_important: u32,
}

#[repr(C)]
struct BitmapInfo {
    bmi_header: BitmapInfoHeader,
    bmi_colors: [u32; 1],
}

const ENUM_CURRENT_SETTINGS: u32 = u32::MAX;

#[repr(C)]
struct DevModeW {
    dm_device_name: [u16; 32],
    dm_spec_version: u16,
    dm_driver_version: u16,
    dm_size: u16,
    dm_driver_extra: u16,
    dm_fields: u32,
    dm_position_x: i32,
    dm_position_y: i32,
    dm_display_orientation: u32,
    dm_display_fixed_output: u32,
    dm_color: i16,
    dm_duplex: i16,
    dm_y_resolution: i16,
    dm_tt_option: i16,
    dm_collate: i16,
    dm_form_name: [u16; 32],
    dm_log_pixels: u16,
    dm_bits_per_pel: u32,
    dm_pels_width: u32,
    dm_pels_height: u32,
    dm_display_flags: u32,
    dm_display_frequency: u32,
    dm_icm_method: u32,
    dm_icm_intent: u32,
    dm_media_type: u32,
    dm_dither_type: u32,
    dm_reserved1: u32,
    dm_reserved2: u32,
    dm_panning_width: u32,
    dm_panning_height: u32,
}

#[link(name = "user32")]
extern "system" {
    fn SetProcessDPIAware() -> i32;
    fn GetSystemMetrics(index: i32) -> i32;
    fn EnumDisplaySettingsW(
        lpsz_device_name: *const u16,
        i_mode_num: u32,
        lp_dev_mode: *mut DevModeW,
    ) -> i32;
    fn GetDC(hwnd: *mut c_void) -> *mut c_void;
    fn ReleaseDC(hwnd: *mut c_void, hdc: *mut c_void) -> i32;
    fn OpenInputDesktop(dw_flags: u32, f_inherit: i32, dw_desired_access: u32) -> *mut c_void;
    fn SetThreadDesktop(h_desktop: *mut c_void) -> i32;
    fn CloseDesktop(h_desktop: *mut c_void) -> i32;
}

/// 将抓屏线程切换到当前活动输入桌面（含锁屏与 UAC `Winlogon` 桌面）。
fn sync_capture_desktop() -> bool {
    const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
    unsafe {
        let h = OpenInputDesktop(0, 0, MAXIMUM_ALLOWED);
        if h.is_null() {
            return false;
        }
        let ok = SetThreadDesktop(h) != 0;
        CloseDesktop(h);
        ok
    }
}

#[link(name = "gdi32")]
extern "system" {
    fn CreateCompatibleDC(hdc: *mut c_void) -> *mut c_void;
    fn DeleteDC(hdc: *mut c_void) -> i32;
    fn SelectObject(hdc: *mut c_void, h: *mut c_void) -> *mut c_void;
    fn DeleteObject(ho: *mut c_void) -> i32;
    fn CreateDIBSection(
        hdc: *mut c_void,
        lpbmi: *const BitmapInfo,
        usage: u32,
        ppv_bits: *mut *mut c_void,
        h_section: *mut c_void,
        offset: u32,
    ) -> *mut c_void;
    fn BitBlt(
        hdc: *mut c_void,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        hdc_src: *mut c_void,
        x1: i32,
        y1: i32,
        rop: u32,
    ) -> i32;
    fn SetStretchBltMode(hdc: *mut c_void, mode: i32) -> i32;
    fn StretchBlt(
        hdc_dest: *mut c_void,
        x_dest: i32,
        y_dest: i32,
        w_dest: i32,
        h_dest: i32,
        hdc_src: *mut c_void,
        x_src: i32,
        y_src: i32,
        w_src: i32,
        h_src: i32,
        rop: u32,
    ) -> i32;
}

/// 声明进程为 DPI 感知，确保 `GetSystemMetrics`、`BitBlt` 与 `SendInput` 均使用真实物理像素。
pub fn set_dpi_aware() {
    unsafe {
        let _ = SetProcessDPIAware();
    }
}

/// 探测 Windows 主显示器物理尺寸（宽、高）。
/// 优先切至当前活跃输入桌面并用 `EnumDisplaySettingsW(ENUM_CURRENT_SETTINGS)` 读取物理模式，
/// 避免服务进程或 DPI 缩放导致拿错/卡在旧分辨率；失败再回退 `GetSystemMetrics`。
pub fn primary_screen_size() -> Option<(u32, u32)> {
    set_dpi_aware();
    let _ = sync_capture_desktop();
    unsafe {
        let mut dm: DevModeW = std::mem::zeroed();
        dm.dm_size = std::mem::size_of::<DevModeW>() as u16;
        if EnumDisplaySettingsW(ptr::null(), ENUM_CURRENT_SETTINGS, &mut dm) != 0
            && dm.dm_pels_width >= 2
            && dm.dm_pels_height >= 2
        {
            return Some((dm.dm_pels_width, dm.dm_pels_height));
        }
    }
    let w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    if w >= 2 && h >= 2 {
        Some((w as u32, h as u32))
    } else {
        None
    }
}

struct GdiCapturer {
    hdc_mem: *mut c_void,
    hbmp: *mut c_void,
    old_obj: *mut c_void,
    bits: *const u8,
    src_x: i32,
    src_y: i32,
    src_w: i32,
    src_h: i32,
    dst_w: usize,
    dst_h: usize,
}

impl GdiCapturer {
    fn new(
        src_x: i32,
        src_y: i32,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
    ) -> Result<Self, MediaError> {
        set_dpi_aware();
        sync_capture_desktop();
        unsafe {
            let hdc_screen = GetDC(ptr::null_mut());
            if hdc_screen.is_null() {
                return Err(MediaError::Decoder("GetDC(NULL) 失败".into()));
            }
            let hdc_mem = CreateCompatibleDC(hdc_screen);
            if hdc_mem.is_null() {
                ReleaseDC(ptr::null_mut(), hdc_screen);
                return Err(MediaError::Decoder("CreateCompatibleDC 失败".into()));
            }
            let bmi = BitmapInfo {
                bmi_header: BitmapInfoHeader {
                    bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                    bi_width: dst_w as i32,
                    // 负高度 = top-down DIB，首行即屏幕顶部
                    bi_height: -(dst_h as i32),
                    bi_planes: 1,
                    bi_bit_count: 32,
                    bi_compression: BI_RGB,
                    bi_size_image: 0,
                    bi_x_pels_per_meter: 0,
                    bi_y_pels_per_meter: 0,
                    bi_clr_used: 0,
                    bi_clr_important: 0,
                },
                bmi_colors: [0],
            };
            let mut bits: *mut c_void = ptr::null_mut();
            let hbmp = CreateDIBSection(
                hdc_mem,
                &bmi,
                DIB_RGB_COLORS,
                &mut bits,
                ptr::null_mut(),
                0,
            );
            ReleaseDC(ptr::null_mut(), hdc_screen);
            if hbmp.is_null() || bits.is_null() {
                DeleteDC(hdc_mem);
                return Err(MediaError::Decoder("CreateDIBSection 失败".into()));
            }
            let old_obj = SelectObject(hdc_mem, hbmp);
            if src_w != dst_w || src_h != dst_h {
                SetStretchBltMode(hdc_mem, COLORONCOLOR);
            }
            Ok(Self {
                hdc_mem,
                hbmp,
                old_obj,
                bits: bits as *const u8,
                src_x,
                src_y,
                src_w: src_w as i32,
                src_h: src_h as i32,
                dst_w: dst_w as usize,
                dst_h: dst_h as usize,
            })
        }
    }

    fn capture(&self) -> Result<&[u8], MediaError> {
        sync_capture_desktop();
        let ok = unsafe {
            let hdc_screen = GetDC(ptr::null_mut());
            if hdc_screen.is_null() {
                return Err(MediaError::Decoder("GetDC(NULL) 失败（桌面不可访问）".into()));
            }
            let r = if self.src_w == self.dst_w as i32 && self.src_h == self.dst_h as i32 {
                BitBlt(
                    self.hdc_mem,
                    0,
                    0,
                    self.dst_w as i32,
                    self.dst_h as i32,
                    hdc_screen,
                    self.src_x,
                    self.src_y,
                    SRCCOPY | CAPTUREBLT,
                )
            } else {
                StretchBlt(
                    self.hdc_mem,
                    0,
                    0,
                    self.dst_w as i32,
                    self.dst_h as i32,
                    hdc_screen,
                    self.src_x,
                    self.src_y,
                    self.src_w,
                    self.src_h,
                    SRCCOPY | CAPTUREBLT,
                )
            };
            ReleaseDC(ptr::null_mut(), hdc_screen);
            r
        };
        if ok == 0 {
            return Err(MediaError::Decoder("GDI 抓屏 BitBlt 失败（桌面不可访问或处于 UAC/锁屏桌面）".into()));
        }
        let len = self.dst_w * self.dst_h * 4;
        Ok(unsafe { std::slice::from_raw_parts(self.bits, len) })
    }
}

impl Drop for GdiCapturer {
    fn drop(&mut self) {
        unsafe {
            if !self.old_obj.is_null() {
                SelectObject(self.hdc_mem, self.old_obj);
            }
            if !self.hbmp.is_null() {
                DeleteObject(self.hbmp);
            }
            if !self.hdc_mem.is_null() {
                DeleteDC(self.hdc_mem);
            }
        }
    }
}

/// 高速 BGRA → I420 缓冲：按 2×2 块整数 BT.601 转换，避免通用 `read_bgra8` 的逐像素开销，
/// 满足 2K@60fps 实时编码预算。
struct FastI420 {
    w: usize,
    h: usize,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl FastI420 {
    fn new(w: usize, h: usize) -> Self {
        let uv_len = (w / 2) * (h / 2);
        Self {
            w,
            h,
            y: vec![16u8; w * h],
            u: vec![128u8; uv_len],
            v: vec![128u8; uv_len],
        }
    }

    fn fill_from_bgra(&mut self, bgra: &[u8]) {
        let w = self.w;
        let h = self.h;
        let stride = w * 4;
        if bgra.len() < stride * h {
            return;
        }
        let half_w = w / 2;
        for row_pair in 0..(h / 2) {
            let y_idx0 = row_pair * 2 * w;
            let uv_idx = row_pair * half_w;
            let src0 = &bgra[row_pair * 2 * stride..(row_pair * 2 + 1) * stride];
            let src1 = &bgra[(row_pair * 2 + 1) * stride..(row_pair * 2 + 2) * stride];
            let (y_row0, y_row1) = self.y[y_idx0..y_idx0 + 2 * w].split_at_mut(w);
            let u_row = &mut self.u[uv_idx..uv_idx + half_w];
            let v_row = &mut self.v[uv_idx..uv_idx + half_w];

            for (((((p0, p1), yd0), yd1), ud), vd) in src0
                .chunks_exact(8)
                .zip(src1.chunks_exact(8))
                .zip(y_row0.chunks_exact_mut(2))
                .zip(y_row1.chunks_exact_mut(2))
                .zip(u_row.iter_mut())
                .zip(v_row.iter_mut())
            {
                let (b00, g00, r00) = (p0[0] as i32, p0[1] as i32, p0[2] as i32);
                let (b01, g01, r01) = (p0[4] as i32, p0[5] as i32, p0[6] as i32);
                let (b10, g10, r10) = (p1[0] as i32, p1[1] as i32, p1[2] as i32);
                let (b11, g11, r11) = (p1[4] as i32, p1[5] as i32, p1[6] as i32);

                yd0[0] = (((66 * r00 + 129 * g00 + 25 * b00 + 128) >> 8) + 16) as u8;
                yd0[1] = (((66 * r01 + 129 * g01 + 25 * b01 + 128) >> 8) + 16) as u8;
                yd1[0] = (((66 * r10 + 129 * g10 + 25 * b10 + 128) >> 8) + 16) as u8;
                yd1[1] = (((66 * r11 + 129 * g11 + 25 * b11 + 128) >> 8) + 16) as u8;

                // 2x2 取主像素计算 UV（桌面文字与高帧率下更快且无额外滤波开销）
                *ud = (((-38 * r00 - 74 * g00 + 112 * b00 + 128) >> 8) + 128) as u8;
                *vd = (((112 * r00 - 94 * g00 - 18 * b00 + 128) >> 8) + 128) as u8;
            }
        }
    }
}

impl YUVSource for FastI420 {
    fn dimensions(&self) -> (usize, usize) {
        (self.w, self.h)
    }

    fn strides(&self) -> (usize, usize, usize) {
        (self.w, self.w / 2, self.w / 2)
    }

    fn y(&self) -> &[u8] {
        &self.y
    }

    fn u(&self) -> &[u8] {
        &self.u
    }

    fn v(&self) -> &[u8] {
        &self.v
    }
}

/// 按输出分辨率和帧率推算 Auto 档默认目标码率（bps），兼顾局域网高分屏 60fps 清晰流畅。
pub fn recommended_bitrate_bps(width: u32, height: u32, fps: u32) -> u32 {
    let pixels = (width as u64).saturating_mul(height as u64);
    let ref_pixels = 1920u64 * 1080u64;
    let base_bps = (8_000_000u64.saturating_mul(pixels) / ref_pixels).clamp(2_000_000, 16_000_000);
    let fps_scaled = base_bps.saturating_mul((fps as u64).max(15)) / 30;
    fps_scaled.clamp(2_000_000, 36_000_000) as u32
}

#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(u_period: u32) -> u32;
    fn timeEndPeriod(u_period: u32) -> u32;
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateWaitableTimerExW(
        lp_timer_attributes: *const c_void,
        lp_timer_name: *const u16,
        dw_flags: u32,
        dw_desired_access: u32,
    ) -> *mut c_void;
    fn SetWaitableTimer(
        h_timer: *mut c_void,
        lp_due_time: *const i64,
        l_period: i32,
        pfn_completion_routine: *const c_void,
        lp_arg_to_completion_routine: *const c_void,
        f_resume: i32,
    ) -> i32;
    fn WaitForSingleObject(h_handle: *mut c_void, dw_milliseconds: u32) -> u32;
    fn CloseHandle(h_object: *mut c_void) -> i32;
}

/// 将 Windows 系统定时器粒度提升到 1ms（默认 15.6ms 会把 60fps 的 sleep 锁死在 ~30fps），
/// 线程退出时自动还原。
struct WinTimerResolution;

impl WinTimerResolution {
    fn acquire_1ms() -> Self {
        unsafe {
            let _ = timeBeginPeriod(1);
        }
        Self
    }
}

impl Drop for WinTimerResolution {
    fn drop(&mut self) {
        unsafe {
            let _ = timeEndPeriod(1);
        }
    }
}

/// Windows 10/11 高精度等待定时器（绕开后台无窗口进程对 `timeBeginPeriod(1)` 的节流忽略）。
struct WinHighResPacer {
    _res: WinTimerResolution,
    timer: *mut c_void,
}

impl WinHighResPacer {
    fn new() -> Self {
        const CREATE_WAITABLE_TIMER_HIGH_RESOLUTION: u32 = 2;
        const TIMER_ALL_ACCESS: u32 = 0x001F_0003;
        let res = WinTimerResolution::acquire_1ms();
        let timer = unsafe {
            CreateWaitableTimerExW(
                ptr::null(),
                ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
        };
        Self { _res: res, timer }
    }

    fn sleep(&self, dur: Duration) {
        if dur <= Duration::from_micros(500) {
            std::thread::yield_now();
            return;
        }
        if !self.timer.is_null() {
            let due_100ns = -((dur.as_nanos() / 100).max(1) as i64);
            unsafe {
                if SetWaitableTimer(self.timer, &due_100ns, 0, ptr::null(), ptr::null(), 0) != 0 {
                    let wait_ms = (dur.as_millis() as u32).saturating_add(50);
                    let _ = WaitForSingleObject(self.timer, wait_ms);
                    return;
                }
            }
        }
        std::thread::sleep(dur);
    }
}

impl Drop for WinHighResPacer {
    fn drop(&mut self) {
        if !self.timer.is_null() {
            unsafe {
                let _ = CloseHandle(self.timer);
            }
        }
    }
}

enum WinEncoder {
    Mf(crate::win_mf::MfH264Encoder),
    OpenH264 {
        enc: Encoder,
        yuv: FastI420,
    },
}

/// 启动 Windows 桌面采集（DXGI 优先，GDI 回退）+ H.264 编码线程（Media Foundation 优先，OpenH264 回退），持续产出 Annex-B AU。
pub fn spawn_windows_source(
    opts: CaptureOptions,
) -> Result<(mpsc::Receiver<Au>, Arc<AtomicBool>, JoinHandle<()>), MediaError> {
    let (raw_ew, raw_eh) = ffmpeg::scaled_size(opts.width, opts.height, opts.scale);
    // H.264 4:2:0 要求宽高为偶数
    let ew = (raw_ew & !1).max(2);
    let eh = (raw_eh & !1).max(2);
    let fps = opts.fps.clamp(1, 60);
    let bps = if opts.max_bitrate_kbps > 0 {
        opts.max_bitrate_kbps.saturating_mul(1000)
    } else {
        recommended_bitrate_bps(ew, eh, fps)
    };

    let gop = (fps * 2).max(15);
    let quality_mode = opts.max_bitrate_kbps == 0;
    let mut encoder = match crate::win_mf::MfH264Encoder::new_with_mode(ew, eh, fps, bps, gop, quality_mode) {
        Ok(mf) => {
            tracing::info!(
                encoder = mf.name(),
                hw = mf.is_hardware(),
                quality_mode,
                ew,
                eh,
                fps,
                bps,
                "Windows 已启用 Media Foundation H.264 编码器"
            );
            WinEncoder::Mf(mf)
        }
        Err(e) => {
            tracing::info!(error = %e, "Media Foundation H.264 不可用，回退内置 OpenH264 软编");
            let enc_threads = std::thread::available_parallelism()
                .map(|n| n.get().clamp(2, 4) as u16)
                .unwrap_or(4);
            let cfg = EncoderConfig::new()
                .bitrate(BitRate::from_bps(bps))
                .max_frame_rate(FrameRate::from_hz(fps as f32))
                .usage_type(UsageType::ScreenContentRealTime)
                .rate_control_mode(RateControlMode::Bitrate)
                .complexity(Complexity::Medium)
                .num_threads(enc_threads)
                .adaptive_quantization(false)
                .background_detection(false)
                .scene_change_detect(false)
                .skip_frames(false)
                .sps_pps_strategy(SpsPpsStrategy::ConstantId)
                .intra_frame_period(IntraFramePeriod::from_num_frames(gop))
                .profile(Profile::Baseline)
                .level(Level::Level_5_2);
            let enc = Encoder::with_api_config(OpenH264API::from_source(), cfg)
                .map_err(|e| MediaError::Decoder(format!("初始化 OpenH264 编码器失败: {e}")))?;
            WinEncoder::OpenH264 { enc, yuv: FastI420::new(ew as usize, eh as usize) }
        }
    };

    let (tx, rx) = mpsc::channel::<Au>(4);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_cap = stop.clone();
    let stop_enc = stop.clone();
    let use_mf = matches!(encoder, WinEncoder::Mf(_));
    let ew_usize = ew as usize;
    let eh_usize = eh as usize;
    let buf_bytes = if use_mf {
        ew_usize * eh_usize * 3 / 2
    } else {
        ew_usize * eh_usize * 4
    };

    enum EncJob {
        Nv12(Vec<u8>),
        Bgra(Vec<u8>),
        Repeat,
    }

    let (job_tx, job_rx) = std::sync::mpsc::sync_channel::<EncJob>(1);
    let (free_tx, free_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(2);
    for _ in 0..2 {
        let _ = free_tx.try_send(vec![0u8; buf_bytes]);
    }

    let enc_worker = std::thread::Builder::new()
        .name("lanlink-win-enc".to_string())
        .spawn(move || {
            let started = Instant::now();
            let mut first = true;
            let mut stat_frames = 0u32;
            let mut stat_updated = 0u32;
            let mut stat_repeat = 0u32;
            let mut stat_enc_us = 0u64;
            let mut stat_bytes = 0u64;
            while !stop_enc.load(Ordering::Relaxed) {
                let Ok(job) = job_rx.recv() else {
                    break;
                };
                if stop_enc.load(Ordering::Relaxed) {
                    break;
                }
                let t_enc = Instant::now();
                let mut encoded_chunks: Vec<Vec<u8>> = Vec::new();
                match job {
                    EncJob::Nv12(buf) => {
                        stat_updated += 1;
                        if let WinEncoder::Mf(ref mut mf) = encoder {
                            if first {
                                mf.force_keyframe();
                                first = false;
                            }
                            match mf.encode_nv12(&buf) {
                                Ok(v) => encoded_chunks.extend(v),
                                Err(e) => tracing::warn!(error = %e, "MF 编码单帧失败"),
                            }
                        }
                        let _ = free_tx.try_send(buf);
                    }
                    EncJob::Bgra(buf) => {
                        stat_updated += 1;
                        if let WinEncoder::OpenH264 { ref mut enc, ref mut yuv } = encoder {
                            yuv.fill_from_bgra(&buf);
                            if first {
                                enc.force_intra_frame();
                                first = false;
                            }
                            match enc.encode(yuv) {
                                Ok(bs) => {
                                    let mut raw = Vec::with_capacity(16 * 1024);
                                    bs.write_vec(&mut raw);
                                    if !raw.is_empty() {
                                        encoded_chunks.push(raw);
                                    }
                                }
                                Err(e) => tracing::warn!(error = %e, "OpenH264 编码单帧失败"),
                            }
                        }
                        let _ = free_tx.try_send(buf);
                    }
                    EncJob::Repeat => {
                        stat_repeat += 1;
                        match &mut encoder {
                            WinEncoder::Mf(mf) => match mf.encode_repeat_last() {
                                Ok(v) => encoded_chunks.extend(v),
                                Err(e) => tracing::warn!(error = %e, "MF 复用帧编码失败"),
                            },
                            WinEncoder::OpenH264 { enc, yuv } => match enc.encode(yuv) {
                                Ok(bs) => {
                                    let mut raw = Vec::with_capacity(4 * 1024);
                                    bs.write_vec(&mut raw);
                                    if !raw.is_empty() {
                                        encoded_chunks.push(raw);
                                    }
                                }
                                Err(e) => tracing::warn!(error = %e, "OpenH264 复用帧编码失败"),
                            },
                        }
                    }
                }
                stat_enc_us += t_enc.elapsed().as_micros() as u64;
                for raw in encoded_chunks {
                    if raw.is_empty() {
                        continue;
                    }
                    stat_frames += 1;
                    stat_bytes += raw.len() as u64;
                    let mut data = Vec::with_capacity(6 + raw.len());
                    data.extend_from_slice(&[0, 0, 0, 1, 0x09, 0x10]);
                    data.extend_from_slice(&raw);
                    let keyframe = annexb::is_keyframe_au(&data);
                    let ts_us = started.elapsed().as_micros() as u64;
                    if tx.blocking_send(Au { ts_us, data, keyframe }).is_err() {
                        return;
                    }
                }
                if stat_frames >= 120 {
                    let avg_enc_ms = (stat_enc_us as f64) / (stat_frames as f64) / 1000.0;
                    let avg_au_bytes = stat_bytes / (stat_frames as u64);
                    tracing::info!(
                        frames = stat_frames,
                        updated = stat_updated,
                        repeat = stat_repeat,
                        avg_enc_ms = format_args!("{avg_enc_ms:.2}"),
                        avg_au_bytes,
                        "Windows 编码流水线统计"
                    );
                    stat_frames = 0;
                    stat_updated = 0;
                    stat_repeat = 0;
                    stat_enc_us = 0;
                    stat_bytes = 0;
                }
            }
        })
        .map_err(MediaError::Io)?;

    let worker = std::thread::Builder::new()
        .name("lanlink-win-cap".to_string())
        .spawn(move || {
            set_dpi_aware();
            sync_capture_desktop();
            let pacer = WinHighResPacer::new();
            let mut dxgi = match crate::win_dxgi::DxgiCapturer::new(
                opts.grab_x,
                opts.grab_y,
                opts.width,
                opts.height,
                ew,
                eh,
            ) {
                Ok(c) => {
                    tracing::info!(src_w = opts.width, src_h = opts.height, ew, eh, "Windows 已启用 DXGI Desktop Duplication GPU 采集");
                    Some(c)
                }
                Err(e) => {
                    tracing::info!(error = %e, "DXGI 采集不可用，自动回退 GDI 采集");
                    None
                }
            };
            let mut gdi: Option<GdiCapturer> = None;
            if dxgi.is_none() {
                gdi = match GdiCapturer::new(opts.grab_x, opts.grab_y, opts.width, opts.height, ew, eh) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        tracing::warn!(error = %e, "Windows GDI 抓屏初始化失败");
                        drop(job_tx);
                        let _ = enc_worker.join();
                        return;
                    }
                };
            }
            let frame_interval = Duration::from_secs_f64(1.0 / fps as f64);
            let mut next_tick = Instant::now();
            let mut fail_logged = false;
            let mut has_sent_any = false;
            let mut dxgi_retry_at: Option<Instant> = if dxgi.is_none() {
                Some(Instant::now() + Duration::from_secs(10))
            } else {
                None
            };

            let send_frame = |b: &[u8]| -> bool {
                let mut buf = free_rx.try_recv().unwrap_or_else(|_| vec![0u8; buf_bytes]);
                if buf.len() != buf_bytes {
                    buf.resize(buf_bytes, 0);
                }
                let job = if use_mf {
                    crate::win_mf::bgra_to_nv12_into(b, &mut buf, ew_usize, eh_usize);
                    EncJob::Nv12(buf)
                } else {
                    buf.copy_from_slice(&b[..buf_bytes]);
                    EncJob::Bgra(buf)
                };
                job_tx.send(job).is_ok()
            };

            while !stop_cap.load(Ordering::Relaxed) {
                let now = Instant::now();
                if now < next_tick {
                    pacer.sleep((next_tick - now).min(Duration::from_millis(16)));
                    continue;
                }
                next_tick += frame_interval;
                if next_tick + frame_interval < now {
                    next_tick = now;
                }

                if let Some(ref mut dc) = dxgi {
                    // 非阻塞立即取最新桌面帧（timeout=0）：由 next_tick + 高精度定时器控频；
                    // 桌面静止时直接送 Repeat 给编码线程零拷贝复用 last_buf，恒定 60fps。
                    match dc.capture(0) {
                        Ok(crate::win_dxgi::DxgiFrame::Updated(b)) => {
                            fail_logged = false;
                            if !send_frame(b) {
                                break;
                            }
                            has_sent_any = true;
                        }
                        Ok(crate::win_dxgi::DxgiFrame::Unchanged) => {
                            if has_sent_any {
                                if job_tx.send(EncJob::Repeat).is_err() {
                                    break;
                                }
                            } else {
                                if gdi.is_none() {
                                    gdi = GdiCapturer::new(opts.grab_x, opts.grab_y, opts.width, opts.height, ew, eh).ok();
                                }
                                if let Some(ref gc) = gdi {
                                    if let Ok(b) = gc.capture() {
                                        if !send_frame(b) {
                                            break;
                                        }
                                        has_sent_any = true;
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "DXGI 采集异常，切换 GDI 回退");
                            dxgi = None;
                            dxgi_retry_at = Some(Instant::now() + Duration::from_secs(2));
                            sync_capture_desktop();
                            if gdi.is_none() {
                                gdi = GdiCapturer::new(opts.grab_x, opts.grab_y, opts.width, opts.height, ew, eh).ok();
                            }
                        }
                    }
                } else if let Some(ref gc) = gdi {
                    let cap_res = match gc.capture() {
                        Ok(b) => Ok(b),
                        Err(e) => {
                            if sync_capture_desktop() {
                                gc.capture()
                            } else {
                                Err(e)
                            }
                        }
                    };
                    match cap_res {
                        Ok(b) => {
                            fail_logged = false;
                            if !send_frame(b) {
                                break;
                            }
                            has_sent_any = true;
                            if dxgi_retry_at.is_some_and(|t| Instant::now() >= t) {
                                if let Ok(dc) = crate::win_dxgi::DxgiCapturer::new(
                                    opts.grab_x,
                                    opts.grab_y,
                                    opts.width,
                                    opts.height,
                                    ew,
                                    eh,
                                ) {
                                    tracing::info!("Windows 桌面已恢复，重新启用 DXGI GPU 采集");
                                    dxgi = Some(dc);
                                    dxgi_retry_at = None;
                                } else {
                                    dxgi_retry_at = Some(Instant::now() + Duration::from_secs(10));
                                }
                            }
                        }
                        Err(e) => {
                            if !fail_logged {
                                tracing::warn!(error = %e, "Windows GDI 抓屏失败，等待桌面恢复");
                                fail_logged = true;
                            }
                            pacer.sleep(Duration::from_millis(100));
                            continue;
                        }
                    }
                } else {
                    break;
                }
            }
            drop(job_tx);
            let _ = enc_worker.join();
        })
        .map_err(MediaError::Io)?;

    Ok((rx, stop, worker))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openh264_encodes_2560x1440_bgra_frame() {
        let w = 2560usize;
        let h = 1440usize;
        let mut bgra = vec![0u8; w * h * 4];
        // 上半屏纯红 (BGRA: 0,0,255,255)、下半屏纯蓝 (BGRA: 255,0,0,255)，验证步长=4与通道顺序
        for y in 0..h {
            let (b, g, r) = if y < h / 2 { (0u8, 0u8, 255u8) } else { (255u8, 0u8, 0u8) };
            for x in 0..w {
                let idx = (y * w + x) * 4;
                bgra[idx] = b;
                bgra[idx + 1] = g;
                bgra[idx + 2] = r;
                bgra[idx + 3] = 255;
            }
        }
        let mut yuv = FastI420::new(w, h);
        yuv.fill_from_bgra(&bgra);

        let cfg = EncoderConfig::new()
            .bitrate(BitRate::from_bps(16_000_000))
            .max_frame_rate(FrameRate::from_hz(60.0))
            .usage_type(UsageType::ScreenContentRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .complexity(Complexity::Low)
            .num_threads(4)
            .adaptive_quantization(false)
            .background_detection(false)
            .scene_change_detect(false)
            .skip_frames(false)
            .sps_pps_strategy(SpsPpsStrategy::ConstantId)
            .intra_frame_period(IntraFramePeriod::from_num_frames(15))
            .profile(Profile::Baseline)
            .level(Level::Level_5_2);
        let mut enc = Encoder::with_api_config(OpenH264API::from_source(), cfg).unwrap();
        let bs = enc.encode(&yuv).unwrap();
        let raw = bs.to_vec();
        assert!(!raw.is_empty(), "2560x1440 首帧编码不能为空");

        // 编码 → 解码闭环验证：确认步长与颜色通道完全一致，不会花屏或红蓝反转
        let mut dec = openh264::decoder::Decoder::new().unwrap();
        let mut rgba = Vec::new();
        for nal in openh264::nal_units(&raw) {
            if let Ok(Some(frame)) = dec.decode(nal) {
                let (dw, dh) = openh264::formats::YUVSource::dimensions(&frame);
                assert_eq!((dw, dh), (w, h));
                rgba.resize(dw * dh * 4, 0);
                frame.write_rgba8(&mut rgba);
            }
        }
        assert_eq!(rgba.len(), w * h * 4, "OpenH264 必须解出完整帧");
        let top = ((h / 4) * w + w / 2) * 4;
        let bot = ((h * 3 / 4) * w + w / 2) * 4;
        assert!(rgba[top] > 200 && rgba[top + 2] < 50, "上半屏应为红色，实际 RGBA={:?}", &rgba[top..top + 4]);
        assert!(rgba[bot + 2] > 200 && rgba[bot] < 50, "下半屏应为蓝色，实际 RGBA={:?}", &rgba[bot..bot + 4]);
    }

    #[test]
    fn devmode_layout_and_primary_screen_size() {
        assert_eq!(std::mem::size_of::<DevModeW>(), 220);
        if let Some((w, h)) = primary_screen_size() {
            assert!(w >= 640 && h >= 480, "意外的屏幕尺寸: {w}x{h}");
        }
    }

    #[test]
    fn recommended_bitrate_scales_for_1080p30() {
        assert_eq!(recommended_bitrate_bps(1920, 1080, 30), 8_000_000);
        assert_eq!(recommended_bitrate_bps(1920, 1080, 60), 16_000_000);
        assert!(recommended_bitrate_bps(1280, 720, 30) >= 3_000_000);
        assert_eq!(recommended_bitrate_bps(640, 360, 15), 2_000_000);
    }

    #[tokio::test]
    async fn windows_capture_source_produces_decodable_h264_aus() {
        let Some((sw, sh)) = primary_screen_size() else {
            return;
        };
        let dxgi_ok = crate::win_dxgi::DxgiCapturer::new(0, 0, sw, sh, sw / 2, sh / 2).is_ok();
        let gdi_ok = GdiCapturer::new(0, 0, sw, sh, sw / 2, sh / 2).and_then(|g| g.capture().map(|b| b.len())).is_ok();
        eprintln!("DIAG sw={sw} sh={sh} dxgi_ok={dxgi_ok} gdi_ok={gdi_ok}");
        if !dxgi_ok && !gdi_ok {
            // 无交互式桌面（如 Session 0 服务环境）时跳过真机抓屏断言
            return;
        }
        let mut opts = CaptureOptions::new(":0.0", sw, sh);
        opts.fps = 15;
        opts.max_bitrate_kbps = 2000;
        opts.scale = 0.5;
        let (mut rx, stop, worker) = match spawn_windows_source(opts) {
            Ok(v) => v,
            Err(_) => return,
        };
        let first = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
        stop.store(true, Ordering::Relaxed);
        let _ = worker.join();
        let au = first.expect("5s 内应产出首帧 AU").expect("通道不能提前关闭");
        assert!(au.keyframe, "首帧必须是 IDR 关键帧");
        assert!(au.data.len() > 6, "AU 负载不能为空");
    }
}
