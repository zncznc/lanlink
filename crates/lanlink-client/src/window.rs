//! 控制端窗口：把 [`watch`] 推来的最新一帧画到屏幕上。
//!
//! ## 线程模型（关键，别改错）
//!
//! winit 的事件循环**必须占住主线程**，而画面的接收与解码跑在 tokio 运行时里。
//! 所以这里把两者拆开：tokio 运行时扔到一个后台线程，主线程专心跑 winit。
//! 窗口的绘制挂在 `AboutToWait` 上——那是 winit 0.30 里「该画一帧了」的位置，
//! 配合 `ControlFlow::Poll` 形成连续的渲染循环。
//!
//! 窗口**不知道「重连」这回事**：帧通道、统计、输入口都放在 [`Live`]（会话槽）里，
//! 跨会话不变；断线时槽里只是把输入口摘掉、把标题改成「正在接回」，
//! 而窗口继续画它手上的最新一帧（残影比黑屏更像「正在恢复」）。
//!
//! 两个线程之间只共享两样东西，都是无锁的：
//! - `watch::Receiver<Option<Frame>>`：tokio 侧不停写「最新一帧」，窗口侧每次绘制
//!   取当前值。**用 watch 而不是队列是有意的**：远控要的是「最新画面」，
//!   追不上时应该丢旧帧，而不是排队把延迟越堆越高。
//! - `Arc<WatchStats>`：状态栏读的统计。
//!
//! ## 为什么用 softbuffer 而不是 GTK / OpenGL
//!
//! 参考项目在这一点上栽过：**GTK 窗口在锁屏/息屏时停止重绘**，控制端界面会假死。
//! softbuffer 直接把一块内存位图交给窗口系统，没有自己的事件循环、没有 GPU 上下文，
//! 在麒麟 V10 的自研桌面（UKUI/openKylin）上也最不容易出意外。

use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::input::{fit_rect, key_action, key_messages, line_units, norm_point, vk_from_key, Mods,
                  Rect, WheelAccum};
use crate::session::{Live, Phase};
use crate::watch::{Frame, WatchStats, WatchStatsSnapshot};
use lanlink_protocol::msg::{C2H, MouseButton as ProtoButton, Quality, VideoSet};
use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, DeviceEvents, EventLoop};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{CursorGrabMode, Window, WindowId};

/// 窗口标题里显示的统计，约每秒刷新一次。
#[derive(Debug, Clone, Default)]
pub struct Overlay {
    pub host_name: String,
    pub screen: (u32, u32),
    pub fps: f64,
    pub kbps: f64,
    pub dropped: u64,
    /// 首帧延迟（ms），未收到首帧时为 None。
    pub first_frame_ms: Option<u64>,
    /// 被控端上报的实测编码帧率（0 = 还没测出来）。
    pub host_fps: f32,
    /// 被控端 CPU 占用（`H2C::Metrics`，0..100）。
    pub cpu_pct: f32,
    /// 被控端内存（MB）。`mem_total_mb == 0` = 还没收到过指标。
    pub mem_used_mb: u64,
    pub mem_total_mb: u64,
    /// 控制端自测的链路往返（微秒）与采样次数（0 = 还没测出来）。
    pub rtt_local_us: u64,
    pub rtt_samples: u64,
    /// 被控端已锁屏 —— 标题上要写明「键鼠已暂停」，否则用户只会觉得「键鼠坏了」。
    pub locked: bool,
    /// 会话阶段（重连中 / 已停止重连）。画面冻住时这是标题上唯一的解释。
    pub phase: Phase,
    /// 阶段说明（断线原因 / 第几次重连）。
    pub note: String,
    /// 传输协议标识（如 RELAY+CHACHA20 / DIRECT+CHACHA20）。
    pub protocol: String,
    /// 瞬时丢帧/丢包率（百分比 0..=100）。
    pub loss_pct: f64,
    /// 网络波动提示（高延迟 / 高丢包 / 重连中）。
    pub jitter_warn: Option<String>,
}

impl Overlay {
    fn title(&self, w: u32, h: u32) -> String {
        let mut s = format!(
            "lanlink · {} · {}x{} · 画面 {}x{} · {:.0} fps · {:.0} kbps",
            self.host_name, self.screen.0, self.screen.1, w, h, self.fps, self.kbps
        );
        // 这里的 fps 是「控制端解出多少帧」，被控端真正编码了多少帧是另一个数 ——
        // 两者差太多就说明瓶颈在解码/网络，而不是对面。
        if self.host_fps > 0.05 {
            s.push_str(&format!(" · 被控端 {:.0} fps", self.host_fps));
        }
        if self.dropped > 0 {
            s.push_str(&format!(" · 丢帧 {}", self.dropped));
        }
        if let Some(ms) = self.first_frame_ms {
            s.push_str(&format!(" · 首帧 {}ms", ms));
        }
        if self.mem_total_mb > 0 {
            s.push_str(&format!(
                " · 被控端 CPU {:.0}% · 内存 {:.1}/{:.1} GB",
                self.cpu_pct,
                self.mem_used_mb as f64 / 1024.0,
                self.mem_total_mb as f64 / 1024.0
            ));
        }
        if self.rtt_samples > 0 {
            s.push_str(&format!(" · 延迟 {:.1}ms", self.rtt_local_us as f64 / 1000.0));
        }
        if self.locked {
            // 仅提示当前处于锁屏界面，不再暂停键鼠。
            s.push_str(" · 已锁屏");
        }
        if let Some(w) = &self.jitter_warn {
            s.push_str(&format!(" · 网络波动({w})"));
        }
        // 断线/重连中排在锁屏之后：画面不动的时候，先解释「为什么不动」。
        if !self.phase.label().is_empty() {
            s.push_str(&format!(" · {}", self.phase.label()));
            if !self.note.is_empty() {
                s.push_str(&format!("（{}）", self.note));
            }
        }
        s
    }
}

struct App {
    /// 会话槽：帧 / 统计 / 输入口 / 状态都从它读，跨会话不变。
    live: Arc<Live>,
    rx: watch::Receiver<Option<Frame>>,
    overlay: Overlay,
    /// 缩放后的位图（0RGB），大小 = 窗口物理尺寸。
    buf: Vec<u32>,
    window: Option<Arc<Window>>,
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    context: Option<softbuffer::Context<Arc<Window>>>,
    painted: u64,
    last_title: std::time::Instant,
    /// 已经画过的帧序号（用 at 判断，避免同帧重画）。
    last_frame_at: Option<std::time::Instant>,
    /// 上一秒的统计，用来看增量。
    prev: WatchStatsSnapshot,
    overlay_since: std::time::Instant,
    /// 到点自动关窗（自测/脚本化验证用；None = 一直开着）。
    deadline: Option<std::time::Instant>,
    /// 当前修饰键状态。判断「这是快捷键还是文本输入」用。
    mods: Mods,
    /// 最近一帧的画面尺寸，用来把光标位置换算成画面坐标。
    frame_sz: Option<(u32, u32)>,
    /// 触摸板的像素滚动要攒够一行才发。
    wheel: WheelAccum,
    /// 捕获模式状态机（纯逻辑在 `capture.rs`，这里只做接线）。
    capture: crate::capture::CaptureCtl,
    /// 启动参数 `--capture`：窗口建好即尝试进入捕获模式。
    capture_start: bool,
    /// 右下角透明性能监控浮窗开关（F9 切换）。
    hud_enabled: bool,
    /// 当前热切换帧率与缩放比例。
    cur_fps: u32,
    cur_scale: f32,
    /// 高延迟链路（RTT > 150ms）是否已自动下调清晰度以消除 TCP 缓冲堆积。
    auto_adapted_rtt: bool,
    /// 建立远程连接的时间戳（用于右下角 HUD 显示持续时长）。
    connected_at: std::time::Instant,
    /// GUI 写入的热切换控制文件（`LANLINK_LIVE_CTRL_FILE`）。
    hot_ctrl_path: Option<PathBuf>,
    last_hot_check: std::time::Instant,
    /// 上报了多少条键鼠消息（收工时的证据数字）。
    input_sent: u64,
    /// 最近邻缩放 X 坐标源字节偏移查表缓存（键为 `(dw, sx0, vw)`）。
    /// 缩放水平采样查找表：`(sx0_byte_off, sx1_byte_off, wx_0_256)`。
    x_lut: Vec<(usize, usize, u32)>,
    x_lut_key: (u32, u32, u32),
    /// 本地视口缩放倍率（1.0 = 完整画面，>1.0 = 局部放大便于看清高分屏文字）。
    zoom: f32,
    /// 放大时视口中心在远端画面中的归一化坐标（0.0..=1.0）。
    pan_x: f32,
    pan_y: f32,
    /// true = 铺满拉伸无黑边，false = 保持宽高比居中适配。
    stretch: bool,
    /// 是否处于 F11 全屏。
    fullscreen: bool,
}

impl App {
    fn new(
        live: Arc<Live>,
        overlay: Overlay,
        deadline: Option<std::time::Instant>,
        capture_start: bool,
    ) -> Self {
        let rx = live.frames();
        Self {
            live,
            rx,
            overlay,
            buf: Vec::new(),
            window: None,
            surface: None,
            context: None,
            painted: 0,
            last_title: std::time::Instant::now(),
            last_frame_at: None,
            prev: WatchStatsSnapshot::default(),
            overlay_since: std::time::Instant::now(),
            deadline,
            mods: Mods::default(),
            frame_sz: None,
            wheel: WheelAccum::default(),
            capture: crate::capture::CaptureCtl::new(),
            capture_start,
            hud_enabled: true,
            cur_fps: 30,
            cur_scale: 1.0,
            auto_adapted_rtt: false,
            connected_at: std::time::Instant::now(),
            hot_ctrl_path: std::env::var_os("LANLINK_LIVE_CTRL_FILE").map(PathBuf::from),
            last_hot_check: std::time::Instant::now(),
            input_sent: 0,
            x_lut: Vec::new(),
            x_lut_key: (0, 0, 0),
            zoom: 1.0,
            pan_x: 0.5,
            pan_y: 0.5,
            stretch: false,
            fullscreen: false,
        }
    }

    fn apply_live_video(&mut self, fps: Option<u32>, scale: Option<f32>) {
        if let Some(f) = fps {
            self.cur_fps = f.clamp(5, 60);
        }
        if let Some(s) = scale {
            self.cur_scale = s.clamp(0.25, 1.0);
        }
        let restore_auto = scale.is_some_and(|s| s >= 0.99) || fps.is_some_and(|f| f >= 45);
        if restore_auto {
            self.auto_adapted_rtt = false;
        }
        self.send_input(C2H::VideoSet(VideoSet {
            quality: if restore_auto { Quality::Auto } else { Quality::Keep },
            max_bitrate_kbps: 0,
            fps: fps.unwrap_or(0),
            scale: scale.unwrap_or(0.0),
            chroma: "420".into(),
            encoder: "auto".into(),
        }));
    }

    fn poll_hot_ctrl(&mut self) {
        if self.last_hot_check.elapsed() < std::time::Duration::from_millis(120) {
            return;
        }
        self.last_hot_check = std::time::Instant::now();
        let Some(ref path) = self.hot_ctrl_path else { return };
        let Ok(raw) = std::fs::read_to_string(path) else { return };
        let _ = std::fs::remove_file(path);
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            let fps = v.get("fps").and_then(|x| x.as_u64()).map(|x| x as u32);
            let scale = v.get("scale").and_then(|x| x.as_f64()).map(|x| x as f32);
            if fps.is_some() || scale.is_some() {
                self.apply_live_video(fps, scale);
            }
        }
    }

    /// 计算当前缩放/铺满模式下：(窗口目标矩形, 源帧裁剪起点 sx0/sy0, 源帧裁剪尺寸 vw/vh)。
    fn view_geometry(&self, fw: u32, fh: u32, ww: u32, wh: u32) -> (Rect, u32, u32, u32, u32) {
        let z = self.zoom.clamp(1.0, 3.0);
        let vw = ((fw as f32) / z).round().clamp(1.0, fw as f32) as u32;
        let vh = ((fh as f32) / z).round().clamp(1.0, fh as f32) as u32;
        let max_sx = fw.saturating_sub(vw);
        let max_sy = fh.saturating_sub(vh);
        let sx0 = ((self.pan_x * fw as f32 - vw as f32 * 0.5).clamp(0.0, max_sx as f32)) as u32;
        let sy0 = ((self.pan_y * fh as f32 - vh as f32 * 0.5).clamp(0.0, max_sy as f32)) as u32;
        let r = if self.stretch {
            Rect { ox: 0, oy: 0, w: ww, h: wh }
        } else {
            fit_rect(vw, vh, ww, wh)
        };
        (r, sx0, sy0, vw, vh)
    }

    fn adjust_zoom(&mut self, next_zoom: f32) {
        let z = next_zoom.clamp(1.0, 3.0);
        self.zoom = if z < 1.04 { 1.0 } else { z };
        if self.zoom <= 1.0 {
            self.pan_x = 0.5;
            self.pan_y = 0.5;
        }
        self.last_frame_at = None;
        if let Some(w) = self.window.clone() {
            let s = w.inner_size();
            w.set_title(&self.shown_title(s.width, s.height));
            w.request_redraw();
        }
    }

    /// 画面在窗口里的实际位置与源帧视口（光标换算必须与 blit 严格共用）。
    fn map_cursor_to_remote(&mut self, px: f64, py: f64) -> Option<(f32, f32)> {
        let (fw, fh) = self.frame_sz?;
        let size = self.window.as_ref()?.inner_size();
        let (r, sx0, sy0, vw, vh) = self.view_geometry(fw, fh, size.width, size.height);
        let (u, v) = norm_point(px, py, r)?;
        if self.zoom > 1.01 {
            let mut moved = false;
            let step = 0.03 / self.zoom;
            if u < 0.08 {
                self.pan_x = (self.pan_x - step).max(0.0);
                moved = true;
            } else if u > 0.92 {
                self.pan_x = (self.pan_x + step).min(1.0);
                moved = true;
            }
            if v < 0.08 {
                self.pan_y = (self.pan_y - step).max(0.0);
                moved = true;
            } else if v > 0.92 {
                self.pan_y = (self.pan_y + step).min(1.0);
                moved = true;
            }
            if moved {
                self.last_frame_at = None;
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
        }
        let nx = ((sx0 as f32 + u * vw as f32) / fw as f32).clamp(0.0, 1.0);
        let ny = ((sy0 as f32 + v * vh as f32) / fh as f32).clamp(0.0, 1.0);
        Some((nx, ny))
    }

    fn send_input(&mut self, m: C2H) {
        // 断线期间 `input()` 是 None：消息直接丢掉，不算「发出去了」。
        if let Some(i) = self.live.input() {
            if i.send(m) {
                self.input_sent += 1;
            }
        }
    }

    /// 进/出捕获模式：状态机与系统动作（抓指针、藏光标）必须一起变，且以**系统动作
    /// 的成败**为准 —— 抓握失败还宣称在捕获，用户得到的是「光标能跑、对面不跟着动」
    /// 的最坏组合；解除失败还切回绝对上报，则两套移动同时生效。
    fn set_capture_on(&mut self, want: bool, trigger: &str) {
        let Some(window) = self.window.clone() else { return };
        if want {
            match window.set_cursor_grab(CursorGrabMode::Locked) {
                Ok(()) => {
                    window.set_cursor_visible(false);
                    self.capture.set_enabled(true);
                    info!(trigger, "捕获模式已开启：移动发相对增量（不做画幅换算），F8 退出");
                }
                Err(e) => {
                    warn!(error = %e, "指针锁定失败，捕获模式不启用（继续按绝对坐标上报）");
                    self.capture.set_enabled(false);
                    return;
                }
            }
        } else {
            if let Err(e) = window.set_cursor_grab(CursorGrabMode::None) {
                warn!(error = %e, "解除指针锁定失败：保持捕获模式（切回绝对上报会两套移动并存）");
                return;
            }
            window.set_cursor_visible(true);
            self.capture.set_enabled(false);
            info!(trigger, "捕获模式已关闭：光标回到本地");
        }
        let s = window.inner_size();
        window.set_title(&self.shown_title(s.width, s.height));
    }

    /// 标题 = 既有内容 + 缩放/铺满/捕获模式标注。
    fn shown_title(&self, ww: u32, wh: u32) -> String {
        let mut s = self.overlay.title(ww, wh);
        if self.zoom > 1.01 {
            s.push_str(&format!(" · 缩放 {:.1}x", self.zoom));
        }
        if self.stretch {
            s.push_str(" · 铺满");
        }
        if self.capture.enabled() {
            s.push_str(" · 捕获模式（F8 退出）");
        }
        s
    }

    /// 窗口尺寸变了就重建绘制面。
    fn resize_surface(&mut self, size: winit::dpi::PhysicalSize<u32>) -> Result<()> {
        let (Some(window), Some(context)) = (self.window.as_ref(), self.context.as_ref()) else {
            return Ok(());
        };
        let (w, h) = (size.width.max(1), size.height.max(1));
        let mut surface = self
            .surface
            .take()
            .unwrap_or_else(|| softbuffer::Surface::new(context, window.clone()).unwrap());
        surface
            .resize(
                NonZeroU32::new(w).ok_or_else(|| anyhow!("窗口宽度为 0"))?,
                NonZeroU32::new(h).ok_or_else(|| anyhow!("窗口高度为 0"))?,
            )
            .map_err(|e| anyhow!("重建绘制面失败：{e}"))?;
        self.surface = Some(surface);
        self.buf = vec![0u32; (w as usize) * (h as usize)];
        Ok(())
    }

    /// 把最新一帧按「保持宽高比 + 居中 + 最近邻缩放」铺进窗口位图。
    ///
    /// 最近邻而不是双线性：远程桌面上要看清的是**文字**，糊了的字比重采样的锯齿更难受。
    fn blit(&mut self, frame: &Frame, ww: u32, wh: u32) {
        const BG: u32 = 0x0010_1010;
        let need = (ww as usize) * (wh as usize);
        if self.buf.len() != need {
            self.buf = vec![BG; need];
        }

        if frame.width == 0 || frame.height == 0 {
            self.buf.fill(BG);
            return;
        }
        let expect = (frame.width as usize) * (frame.height as usize) * 4;
        if frame.pixels.len() != expect {
            warn!(
                got = frame.pixels.len(),
                expect, "帧数据长度与宽高不符，跳过这一帧"
            );
            self.buf.fill(BG);
            return;
        }

        let (r, sx0, sy0, vw, vh) = self.view_geometry(frame.width, frame.height, ww, wh);
        let (dw, dh, ox, oy) = (r.w, r.h, r.ox, r.oy);
        if dw == 0 || dh == 0 {
            self.buf.fill(BG);
            return;
        }
        let ww_usize = ww as usize;
        let wh_usize = wh as usize;
        let ox_usize = ox as usize;
        let oy_usize = oy as usize;
        let dw_usize = dw as usize;
        let dh_usize = dh as usize;

        // 仅清零上下左右留白边框，避免每帧对中间数百万有效像素重复写两遍。
        if oy_usize > 0 {
            self.buf[..oy_usize * ww_usize].fill(BG);
        }
        if oy_usize + dh_usize < wh_usize {
            self.buf[(oy_usize + dh_usize) * ww_usize..].fill(BG);
        }
        if ox_usize > 0 || ox_usize + dw_usize < ww_usize {
            for y in oy_usize..oy_usize + dh_usize {
                let row = y * ww_usize;
                if ox_usize > 0 {
                    self.buf[row..row + ox_usize].fill(BG);
                }
                if ox_usize + dw_usize < ww_usize {
                    self.buf[row + ox_usize + dw_usize..row + ww_usize].fill(BG);
                }
            }
        }

        let (fw, fh) = (frame.width as usize, frame.height as usize);
        if sx0 == 0 && sy0 == 0 && vw == frame.width && vh == frame.height && dw_usize == fw && dh_usize == fh {
            // 1:1 尺寸快速路径：无缩放除法，小端 BGRA 直接转 0RGB
            let row_bytes = fw * 4;
            for y in 0..dh_usize {
                let srow = y * row_bytes;
                let drow = (oy_usize + y) * ww_usize + ox_usize;
                let src = &frame.pixels[srow..srow + row_bytes];
                let dst = &mut self.buf[drow..drow + dw_usize];
                for (px, out) in src.chunks_exact(4).zip(dst.iter_mut()) {
                    *out = u32::from_le_bytes([px[0], px[1], px[2], 0]);
                }
            }
        } else {
            // 像素中心对齐的定点双线性插值（256 级权重），消除非 1:1 缩放时的字体断笔/锯齿。
            if self.x_lut_key != (dw, sx0, vw) {
                self.x_lut.clear();
                self.x_lut.reserve(dw_usize);
                let vw_f = vw as f64;
                let dw_f = dw as f64;
                let sx0_f = sx0 as f64;
                let max_x = (fw - 1) as f64;
                let max_xi = fw - 1;
                for x in 0..dw {
                    let pos = (sx0_f + (x as f64 + 0.5) * vw_f / dw_f - 0.5).clamp(0.0, max_x);
                    let x0 = pos.floor() as usize;
                    let x1 = (x0 + 1).min(max_xi);
                    let wx = ((pos - x0 as f64) * 256.0).round() as u32;
                    self.x_lut.push((x0 * 4, x1 * 4, wx));
                }
                self.x_lut_key = (dw, sx0, vw);
            }
            let vh_f = vh as f64;
            let dh_f = dh as f64;
            let sy0_f = sy0 as f64;
            let max_y = (fh - 1) as f64;
            let max_yi = fh - 1;
            let row_bytes = fw * 4;
            for y in 0..dh {
                let pos = (sy0_f + (y as f64 + 0.5) * vh_f / dh_f - 0.5).clamp(0.0, max_y);
                let y0 = pos.floor() as usize;
                let y1 = (y0 + 1).min(max_yi);
                let wy = ((pos - y0 as f64) * 256.0).round() as u32;
                let iwy = 256 - wy;
                let srow0 = &frame.pixels[y0 * row_bytes..(y0 + 1) * row_bytes];
                let srow1 = &frame.pixels[y1 * row_bytes..(y1 + 1) * row_bytes];
                let drow = (oy_usize + y as usize) * ww_usize + ox_usize;
                let dst = &mut self.buf[drow..drow + dw_usize];
                for (&(o0, o1, wx), out) in self.x_lut.iter().zip(dst.iter_mut()) {
                    let iwx = 256 - wx;
                    let w00 = iwx * iwy;
                    let w01 = wx * iwy;
                    let w10 = iwx * wy;
                    let w11 = wx * wy;
                    let b = (srow0[o0] as u32 * w00
                        + srow0[o1] as u32 * w01
                        + srow1[o0] as u32 * w10
                        + srow1[o1] as u32 * w11
                        + 32_768)
                        >> 16;
                    let g = (srow0[o0 + 1] as u32 * w00
                        + srow0[o1 + 1] as u32 * w01
                        + srow1[o0 + 1] as u32 * w10
                        + srow1[o1 + 1] as u32 * w11
                        + 32_768)
                        >> 16;
                    let r = (srow0[o0 + 2] as u32 * w00
                        + srow0[o1 + 2] as u32 * w01
                        + srow1[o0 + 2] as u32 * w10
                        + srow1[o1 + 2] as u32 * w11
                        + 32_768)
                        >> 16;
                    *out = (r << 16) | (g << 8) | b;
                }
            }
        }
        if self.hud_enabled {
            let proto = if self.overlay.protocol.is_empty() {
                "RELAY+CHACHA20"
            } else {
                self.overlay.protocol.as_str()
            };
            let tstr = crate::hud::format_elapsed_hms(self.connected_at.elapsed().as_secs());
            let rtt_ms = (self.overlay.rtt_samples > 0)
                .then_some(self.overlay.rtt_local_us as f64 / 1000.0);
            let hud = crate::hud::HudData {
                protocol: proto,
                time_str: &tstr,
                res_w: frame.width,
                res_h: frame.height,
                fps: self.overlay.fps,
                host_fps: self.overlay.host_fps,
                kbps: self.overlay.kbps,
                rtt_ms,
                loss_pct: self.overlay.loss_pct,
                jitter_msg: self.overlay.jitter_warn.as_deref(),
            };
            crate::hud::draw_bottom_right_hud(&mut self.buf, ww, wh, &hud);
        }
    }

    fn redraw(&mut self) {
        let Some(window) = self.window.clone() else { return };
        let size = window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }

        // 取最新一帧；同一帧不重复重绘
        let frame = self.rx.borrow_and_update().clone();
        if let Some(f) = &frame {
            if Some(f.at) == self.last_frame_at {
                // 没有新帧（断线重连中，或被控端画面静止）：位图不用重画，
                // 但**标题要照旧刷** —— 否则「已断线，正在接回」这句永远不会出现在窗口上，
                // 用户只看到一个冻住的画面，以为程序挂了。
                self.maybe_update_title(&window, size.width, size.height);
                return;
            }
            self.blit(f, size.width, size.height);
            self.frame_sz = Some((f.width, f.height)); // 光标换算要用
            self.last_frame_at = Some(f.at);
        } else {
            // 还没收到首帧：画个深灰底，窗口不是白的就不至于像卡死
            let need = (size.width as usize) * (size.height as usize);
            if self.buf.len() != need {
                self.buf = vec![0x0010_1010u32; need];
            }
        }

        // surface 的借用放在最后：blit 也要用 &mut self
        let Some(surface) = self.surface.as_mut() else { return };
        let mut sb = match surface.buffer_mut() {
            Ok(b) => b,
            Err(e) => {
                debug!("取绘制缓冲失败：{e}");
                return;
            }
        };
        let n = sb.len().min(self.buf.len());
        sb[..n].copy_from_slice(&self.buf[..n]);
        if let Err(e) = sb.present() {
            debug!("呈现失败：{e}");
            return;
        }
        self.painted += 1;
        self.maybe_update_title(&window, size.width, size.height);
    }

    /// 标题每秒刷一次，避免每帧 `set_title` 触发窗口系统重排。
    fn maybe_update_title(&mut self, window: &Window, ww: u32, wh: u32) {
        if self.last_title.elapsed() < std::time::Duration::from_millis(1000) {
            return;
        }
        self.last_title = std::time::Instant::now();
        self.update_overlay(window, ww, wh);
    }

    /// 每秒刷一次标题。`WatchStatsSnapshot` 里没有 fps/kbps 字段，
    /// 用两次采样之间的**增量**算瞬时值 —— 累计平均在长时间会话里会越算越钝，
    /// 看不出「刚刚掉到 5 fps」这种事。
    fn update_overlay(&mut self, window: &Window, ww: u32, wh: u32) {
        // 重连之后被控端可能换了机器名 / 换了分辨率：每次刷新都从会话槽重取。
        if let Some(h) = self.live.host() {
            self.overlay.host_name = format!("{}({})", h.name, h.os);
            self.overlay.screen = (h.screen.w, h.screen.h);
        }
        let (sw, sh) = self.live.stats().size();
        if sw > 0 && sh > 0 {
            self.overlay.screen = (sw, sh);
        }
        self.overlay.phase = self.live.phase();
        self.overlay.note = self.live.note();
        let s = self.live.stats().snapshot();
        let el = self.overlay_since.elapsed().as_secs_f64().max(1e-6);
        let d_decoded = s.decoded.saturating_sub(self.prev.decoded) as f64;
        let d_dropped = s.dropped.saturating_sub(self.prev.dropped) as f64;
        let d_bytes = s.bytes.saturating_sub(self.prev.bytes) as f64;
        self.overlay.fps = d_decoded / el;
        self.overlay.kbps = d_bytes * 8.0 / el / 1000.0;
        self.overlay.loss_pct = if d_decoded + d_dropped > 0.0 {
            (d_dropped * 100.0) / (d_decoded + d_dropped)
        } else {
            0.0
        };
        self.overlay.dropped = s.dropped;
        self.overlay.first_frame_ms = (s.first_frame_ms > 0).then_some(s.first_frame_ms);
        self.overlay.host_fps = s.host_fps_x10 as f32 / 10.0;
        {
            // 每次刷新都重取：重连会把状态换成新会话的。
            let st = self.live.status();
            let h = st.snapshot();
            self.overlay.cpu_pct = h.cpu_pct_x100 as f32 / 100.0;
            self.overlay.mem_used_mb = h.mem_used_mb;
            self.overlay.mem_total_mb = h.mem_total_mb;
            self.overlay.rtt_local_us = h.rtt_local_us;
            self.overlay.rtt_samples = h.rtt_samples;
            // 没收到过 SystemState 就当作「没锁」：老版本被控端不发这条，
            // 不能因为它不说话就把用户的键鼠标成暂停。
            self.overlay.locked = h.known && h.locked;
        }
        self.overlay.jitter_warn = if !self.overlay.phase.label().is_empty() {
            Some("RECONNECTING".to_string())
        } else if self.overlay.rtt_samples > 0 && self.overlay.rtt_local_us > 150_000 {
            if !self.auto_adapted_rtt && self.overlay.rtt_samples >= 2 {
                self.auto_adapted_rtt = true;
                self.cur_fps = 24;
                self.cur_scale = 0.55;
                self.send_input(C2H::VideoSet(VideoSet {
                    quality: Quality::Fast,
                    max_bitrate_kbps: 1500,
                    fps: 24,
                    scale: 0.55,
                    chroma: "420".into(),
                    encoder: "auto".into(),
                }));
            }
            Some("HIGH RTT".to_string())
        } else if self.overlay.loss_pct > 3.0 {
            Some("PACKET LOSS".to_string())
        } else {
            None
        };
        self.prev = s;
        self.overlay_since = std::time::Instant::now();
        window.set_title(&self.shown_title(ww, wh));
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title(self.overlay.title(0, 0))
            .with_inner_size(winit::dpi::LogicalSize::new(1280.0, 720.0))
            .with_maximized(true);
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                warn!("创建窗口失败：{e}");
                event_loop.exit();
                return;
            }
        };
        let context = match softbuffer::Context::new(window.clone()) {
            Ok(c) => c,
            Err(e) => {
                warn!("初始化 softbuffer 失败：{e}");
                event_loop.exit();
                return;
            }
        };
        self.context = Some(context);
        self.window = Some(window.clone());
        if let Err(e) = self.resize_surface(window.inner_size()) {
            warn!("{e}");
            event_loop.exit();
        }
        info!("窗口已就绪");
        if self.capture_start {
            self.set_capture_on(true, "启动参数");
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                if let Err(e) = self.resize_surface(size) {
                    warn!("{e}");
                }
                self.last_frame_at = None; // 尺寸变了，强制重画
                if let Some(w) = self.window.as_ref() {
                    w.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => self.redraw(),
            // ── 键鼠上报（M2.5）──
            WindowEvent::ModifiersChanged(m) => {
                self.mods = Mods::from_state(m.state());
            }
            WindowEvent::CursorMoved { position, .. } => {
                // 捕获模式下本地指针被钉死在窗口里，绝对坐标失去意义 ——
                // 移动一律走 DeviceEvent 的原始增量（见 device_event）。
                if self.capture.enabled() {
                    return;
                }
                if let Some((x, y)) = self.map_cursor_to_remote(position.x, position.y) {
                    self.send_input(C2H::MouseMoveAbs { x, y });
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if let Some(b) = proto_button(button) {
                    let down = state == ElementState::Pressed;
                    self.send_input(C2H::MouseButton { button: b, down });
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                // winit 的正方向是「内容向右/向下滚动」，也就是向上滚 —— 和协议一致（正 = 上/右）。
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => line_units(x, y),
                    MouseScrollDelta::PixelDelta(p) => self.wheel.feed_pixels(p.x, p.y),
                };
                // Ctrl+Alt+滚轮：本地缩放远端画面（避免每次都去切分辨率）
                if self.mods.ctrl && self.mods.alt && dy != 0 {
                    let factor = if dy > 0 { 1.15 } else { 1.0 / 1.15 };
                    self.adjust_zoom(self.zoom * factor);
                    return;
                }
                if dx != 0 || dy != 0 {
                    self.send_input(C2H::MouseWheel { dx, dy });
                }
            }
            WindowEvent::KeyboardInput { event, is_synthetic, .. } => {
                // 焦点切换时 winit 会补发「合成」的按下/松开事件。转发过去就成了
                // 在对面莫名其妙敲一下键 —— 必须丢掉。
                if is_synthetic {
                    return;
                }
                // F8 = 捕获模式开关。这条键是**本地**动作，绝不转发到对面
                // （否则「退出捕获」顺手就在被控桌面上按了一次 F8）。
                if event.state == ElementState::Pressed
                    && !event.repeat
                    && matches!(event.physical_key, PhysicalKey::Code(KeyCode::F8))
                {
                    let want = !self.capture.enabled();
                    self.set_capture_on(want, "F8");
                    return;
                }
                if event.state == ElementState::Pressed
                    && !event.repeat
                    && matches!(event.physical_key, PhysicalKey::Code(KeyCode::F9))
                {
                    self.hud_enabled = !self.hud_enabled;
                    self.last_frame_at = None;
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                    return;
                }
                if event.state == ElementState::Pressed
                    && !event.repeat
                    && matches!(event.physical_key, PhysicalKey::Code(KeyCode::F11))
                {
                    self.fullscreen = !self.fullscreen;
                    if let Some(w) = &self.window {
                        let fs = if self.fullscreen {
                            Some(winit::window::Fullscreen::Borderless(None))
                        } else {
                            None
                        };
                        w.set_fullscreen(fs);
                    }
                    return;
                }
                if event.state == ElementState::Pressed && !event.repeat && self.mods.ctrl && self.mods.alt {
                    match event.physical_key {
                        PhysicalKey::Code(KeyCode::Digit1) => {
                            self.apply_live_video(None, Some(1.0));
                            return;
                        }
                        PhysicalKey::Code(KeyCode::Digit2) => {
                            self.apply_live_video(None, Some(0.75));
                            return;
                        }
                        PhysicalKey::Code(KeyCode::Digit3) => {
                            self.apply_live_video(None, Some(0.5));
                            return;
                        }
                        PhysicalKey::Code(KeyCode::Equal) => {
                            self.adjust_zoom(self.zoom * 1.2);
                            return;
                        }
                        PhysicalKey::Code(KeyCode::Minus) => {
                            self.adjust_zoom(self.zoom / 1.2);
                            return;
                        }
                        PhysicalKey::Code(KeyCode::Digit0) => {
                            self.adjust_zoom(1.0);
                            return;
                        }
                        PhysicalKey::Code(KeyCode::KeyS) => {
                            self.stretch = !self.stretch;
                            self.last_frame_at = None;
                            if let Some(w) = self.window.clone() {
                                let s = w.inner_size();
                                w.set_title(&self.shown_title(s.width, s.height));
                                w.request_redraw();
                            }
                            return;
                        }
                        PhysicalKey::Code(KeyCode::KeyF) => {
                            let next = match self.cur_fps {
                                30 => 60,
                                60 => 15,
                                15 => 24,
                                _ => 30,
                            };
                            self.apply_live_video(Some(next), None);
                            return;
                        }
                        _ => {}
                    }
                }
                let vk = match event.physical_key {
                    PhysicalKey::Code(c) => vk_from_key(c),
                    PhysicalKey::Unidentified(_) => None,
                };
                let pressed = event.state == ElementState::Pressed;
                let action = key_action(
                    vk,
                    event.text.as_deref(),
                    pressed,
                    event.repeat,
                    &self.mods,
                );
                for m in key_messages(&action) {
                    self.send_input(m);
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                if let Some(w) = self.window.as_ref() {
                    let _ = self.resize_surface(w.inner_size());
                }
            }
            _ => {}
        }
    }

    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device: winit::event::DeviceId,
        event: DeviceEvent,
    ) {
        // 捕获模式的移动走这里：winit 的原始设备增量（Windows 后端经
        // RIDEV_INPUTSINK 注册，窗口不在前台也收得到 —— 夜批里没人点窗口）。
        // 关闭状态下 CaptureCtl::motion 恒返回空，这条回调在非捕获时是免费的。
        if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event {
            for (ix, iy) in self.capture.motion(dx, dy) {
                self.send_input(C2H::MouseMoveRel { dx: ix, dy: iy });
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.poll_hot_ctrl();
        // 会话槽说「不再重连了」：窗口没有画面来源，留着只是个冻住的图。
        // 关窗而不是挂着，是为了让脚本拿到一个确定的退出（退出码由 main 决定）。
        if self.live.phase() == Phase::Finished {
            info!(reason = %self.live.note(), "不再重连，关闭窗口");
            event_loop.exit();
            return;
        }
        // 到点自动收工 —— 没有这个，脚本化验证就只能靠人去点关闭按钮。
        if let Some(d) = self.deadline {
            if std::time::Instant::now() >= d {
                info!("已到指定时长，自动关窗");
                event_loop.exit();
                return;
            }
        }
        if let Some(w) = self.window.as_ref() {
            w.request_redraw();
        }
    }
}

/// 跑窗口，直到用户关掉它。
///
/// **必须在主线程调用**（winit 的硬性要求）。tokio 运行时应该已经跑在别的线程上，
/// 这里的 `rx` 就是从那边 `VideoWatcher::subscribe()` 拿到的；`input` 为 `None` 就是只读模式。
pub fn run(
    live: Arc<Live>,
    overlay: Overlay,
    seconds: Option<f64>,
    capture_start: bool,
) -> Result<()> {
    let event_loop = EventLoop::new().context("创建事件循环失败（没有可用的显示环境？）")?;
    // Poll：不睡等事件，保证有帧时能立刻画出来
    event_loop.set_control_flow(ControlFlow::Poll);
    // 捕获模式靠 DeviceEvent::MouseMotion；Windows 后端把它映射到
    // RIDEV_INPUTSINK（winit 源码写死：WhenFocused 不挂 INPUTSINK）。无人值守的
    // 夜批没有「前台窗口」可言，必须 Always，否则指针增量一条都进不来。
    event_loop.listen_device_events(DeviceEvents::Always);
    let deadline = seconds.map(|s| std::time::Instant::now() + std::time::Duration::from_secs_f64(s));
    let mut app = App::new(live, overlay, deadline, capture_start);
    event_loop.run_app(&mut app).context("窗口事件循环异常退出")?;
    info!(painted = app.painted, input_sent = app.input_sent, "窗口已关闭");
    Ok(())
}

/// winit 的按钮 → 协议按钮。`Other(_)` 是八键鼠标上的额外键，协议里没有对应项，直接丢掉。
fn proto_button(b: MouseButton) -> Option<ProtoButton> {
    match b {
        MouseButton::Left => Some(ProtoButton::Left),
        MouseButton::Middle => Some(ProtoButton::Middle),
        MouseButton::Right => Some(ProtoButton::Right),
        MouseButton::Back => Some(ProtoButton::X1),
        MouseButton::Forward => Some(ProtoButton::X2),
        MouseButton::Other(_) => None,
    }
}

/// 供状态栏使用：把 `Arc<WatchStats>` 的当前值快照出来。
pub fn snapshot(stats: &Arc<WatchStats>) -> WatchStatsSnapshot {
    stats.snapshot()
}

/// 读一眼「有没有画面」——无窗口环境（CI / 无 X11）下自测用。
pub fn has_frame(rx: &watch::Receiver<Option<Frame>>) -> bool {
    rx.borrow().is_some()
}

/// 统计里的 `dropped` 是原子量，窗口线程需要能看见它。
pub fn dropped(stats: &Arc<WatchStats>) -> u64 {
    stats.dropped.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn frame(w: u32, h: u32, rgb: (u8, u8, u8)) -> Frame {
        // watch::Frame 的像素是 BGRA
        let mut px = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            px.push(rgb.2);
            px.push(rgb.1);
            px.push(rgb.0);
            px.push(255);
        }
        Frame {
            pixels: px,
            width: w,
            height: h,
            ts_us: 0,
            at: Instant::now(),
        }
    }

    fn app_with(frame: Option<Frame>) -> App {
        let live = Arc::new(Live::new());
        // 会话槽的帧通道是 `Live` 自己建的：喂一帧进去，窗口那边就能读到。
        let _ = live.frames_tx().send(frame);
        App::new(live, Overlay::default(), None, false)
    }

    /// 捕获模式必须写进标题：移动路径从「绝对坐标」换成「相对增量」是有感知的
    /// 行为变化，用户低头看标题就该知道现在按 F8 能退出。
    #[test]
    fn capture_mode_is_written_into_the_title() {
        let mut app = app_with(None);
        assert!(!app.shown_title(8, 8).contains("捕获模式"), "没开启不许标注");
        app.capture.set_enabled(true);
        assert!(app.shown_title(8, 8).contains("捕获模式（F8 退出）"));
    }

    #[test]
    fn blit_keeps_aspect_ratio_and_centers() {
        // 4x2 的画面放进 8x8 的窗口：整数倍取 2，画成 8x4，上下各留 2 行
        let mut app = app_with(None);
        let f = frame(4, 2, (255, 0, 0));
        app.blit(&f, 8, 8);

        assert_eq!(app.buf.len(), 64);
        // 左边框：上下留白
        assert_eq!(app.buf[0], 0x0010_1010, "第一行应是背景");
        assert_eq!(app.buf[8 * 2], 0x00FF_0000, "第 3 行应是红画面");
        assert_eq!(app.buf[8 * 6 - 1], 0x00FF_0000, "画面底边还是要红");
        assert_eq!(app.buf[8 * 7], 0x0010_1010, "最后一行应是背景");
    }

    #[test]
    fn blit_maps_bgra_to_0rgb_in_the_right_order() {
        // 纯蓝：BGRA 里 B=255，0RGB 应得 0x0000FF（不是 0xFF0000）
        let mut app = app_with(None);
        app.blit(&frame(2, 2, (0, 0, 255)), 2, 2);
        assert_eq!(app.buf[0], 0x0000_00FF, "蓝/红通道搞反了");
    }

    #[test]
    fn blit_rejects_mismatched_pixel_buffer() {
        // 宽高说是 4x4，像素却只有 2x2 → 拒绝这一帧，但背景要画出来
        let mut app = app_with(None);
        let mut f = frame(4, 4, (255, 255, 255));
        f.pixels.truncate(2 * 2 * 4);
        app.blit(&f, 4, 4);
        assert!(app.buf.iter().all(|p| *p == 0x0010_1010), "坏帧不该画上去");
    }

    #[test]
    fn blit_downscales_full_frame_so_cursor_never_drifts() {
        // 画面比窗口大时等比缩小整屏显示（不再按 1x 裁切，否则鼠标落点与画面错位）。
        // 在 100x200 竖屏底部第 190..=191 行（2:1 缩放后对应整 1 行）放蓝色标记线，缩到 100x100 窗口里应居中占 x=25..75、底部仍可见蓝线。
        let mut app = app_with(None);
        let mut f = frame(100, 200, (0, 255, 0));
        for y in 190..=191 {
            for x in 0..100 {
                let o = (y * 100 + x) * 4;
                f.pixels[o] = 255;     // B
                f.pixels[o + 1] = 0;   // G
                f.pixels[o + 2] = 0;   // R
            }
        }
        app.blit(&f, 100, 100);
        assert_eq!(app.buf.len(), 10000);
        // 左右是黑边，中间 x=50 的第 95 行（对应 190..=191/200）必须是蓝色
        assert_eq!(app.buf[95 * 100 + 0], 0x0010_1010, "左侧应为黑边");
        assert_eq!(app.buf[95 * 100 + 50], 0x0000_00FF, "底部蓝线应完整缩进窗口且位置对齐");
    }

    #[test]
    fn blit_fast_paths_match_reference_bilinear() {
        fn ref_blit(f: &Frame, ww: u32, wh: u32) -> Vec<u32> {
            let mut out = vec![0x0010_1010; (ww * wh) as usize];
            let r = fit_rect(f.width, f.height, ww, wh);
            let (fw, fh) = (f.width as usize, f.height as usize);
            for y in 0..r.h {
                let py = ((y as f64 + 0.5) * fh as f64 / r.h as f64 - 0.5).clamp(0.0, (fh - 1) as f64);
                let y0 = py.floor() as usize;
                let y1 = (y0 + 1).min(fh - 1);
                let wy = ((py - y0 as f64) * 256.0).round() as u32;
                let iwy = 256 - wy;
                for x in 0..r.w {
                    let px = ((x as f64 + 0.5) * fw as f64 / r.w as f64 - 0.5).clamp(0.0, (fw - 1) as f64);
                    let x0 = px.floor() as usize;
                    let x1 = (x0 + 1).min(fw - 1);
                    let wx = ((px - x0 as f64) * 256.0).round() as u32;
                    let iwx = 256 - wx;
                    let o00 = (y0 * fw + x0) * 4;
                    let o01 = (y0 * fw + x1) * 4;
                    let o10 = (y1 * fw + x0) * 4;
                    let o11 = (y1 * fw + x1) * 4;
                    let w00 = iwx * iwy;
                    let w01 = wx * iwy;
                    let w10 = iwx * wy;
                    let w11 = wx * wy;
                    let ch = |c: usize| {
                        (f.pixels[o00 + c] as u32 * w00
                            + f.pixels[o01 + c] as u32 * w01
                            + f.pixels[o10 + c] as u32 * w10
                            + f.pixels[o11 + c] as u32 * w11
                            + 32_768)
                            >> 16
                    };
                    out[((r.oy + y) * ww + r.ox + x) as usize] = (ch(2) << 16) | (ch(1) << 8) | ch(0);
                }
            }
            out
        }

        let mut app = app_with(None);
        let mut f = frame(10, 6, (0, 0, 0));
        for y in 0..6u32 {
            for x in 0..10u32 {
                let o = ((y * 10 + x) * 4) as usize;
                f.pixels[o] = (x * 20) as u8;
                f.pixels[o + 1] = (y * 35) as u8;
                f.pixels[o + 2] = ((x + y) * 12) as u8;
            }
        }
        // 1:1 快速路径
        app.blit(&f, 10, 6);
        assert_eq!(app.buf, ref_blit(&f, 10, 6));
        // 缩小 + 留边
        app.blit(&f, 5, 5);
        assert_eq!(app.buf, ref_blit(&f, 5, 5));
        // 放大 + 留边（同时覆盖 x_lut 重建）
        app.blit(&f, 14, 10);
        assert_eq!(app.buf, ref_blit(&f, 14, 10));

        // 1px 细竖线在 100 -> 67 缩小后不应完全消失（双线性保留笔画能量）
        let mut stroke = frame(100, 40, (0, 0, 0));
        for y in 0..40usize {
            let o = (y * 100 + 50) * 4;
            stroke.pixels[o] = 255;
            stroke.pixels[o + 1] = 255;
            stroke.pixels[o + 2] = 255;
        }
        app.blit(&stroke, 67, 27);
        let lit = app.buf.iter().filter(|&&p| p != 0x0010_1010 && p != 0).count();
        assert!(lit > 0, "细竖线在非整数缩小后不应断笔消失");
    }

    #[test]
    fn title_shows_measured_latency_only_after_a_sample() {
        let mut o = Overlay { host_name: "KIRIN".into(), screen: (1024, 768), ..Default::default() };
        // 还没量到：不写「延迟 0.0ms」那种假数字
        assert!(!o.title(1024, 768).contains("延迟"), "{}", o.title(1024, 768));
        o.rtt_local_us = 450;
        o.rtt_samples = 1;
        assert!(o.title(1024, 768).contains("延迟 0.5ms"), "{}", o.title(1024, 768));
    }

    #[test]
    fn title_shows_host_load_and_lock_state() {
        let mut o = Overlay { host_name: "KIRIN".into(), screen: (1920, 1080), ..Default::default() };
        // 还没收到指标：标题里不该冒出「CPU」「内存」这些空字段
        assert!(!o.title(1280, 720).contains("CPU"));
        assert!(!o.title(1280, 720).contains("已锁屏"));

        o.cpu_pct = 12.4;
        o.mem_used_mb = 3481;
        o.mem_total_mb = 8192;
        let t = o.title(1280, 720);
        assert!(t.contains("CPU 12%"), "{t}");
        assert!(t.contains("3.4/8.0 GB"), "{t}");

        o.locked = true;
        let t = o.title(1280, 720);
        assert!(t.contains("已锁屏"), "{t}");
        assert!(!t.contains("键鼠已暂停"), "{t}");
    }

    #[test]
    fn title_shows_the_host_reported_fps_when_known() {
        let mut o = Overlay { host_name: "KIRIN".into(), screen: (1920, 1080), fps: 28.0, ..Default::default() };
        // 还不知道被控端帧率时不要瞎写一个 0
        assert!(!o.title(1280, 720).contains("被控端"));
        o.host_fps = 30.0;
        let t = o.title(1280, 720);
        assert!(t.contains("被控端 30 fps"), "{t}");
        // 控制端自己的解码帧率仍然在
        assert!(t.contains("28 fps"), "{t}");
    }
}
