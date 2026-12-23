//! 剪贴板同步：**纯逻辑（[`ClipSync`]）+ 平台后端（[`Clipboard`]）**。
//!
//! 分层和键鼠注入那一套一模一样，理由也一样：能在本机用 `cargo test` 钉住的逻辑
//! （去重、防回声、大小上限）全放在与平台无关的状态机里；只有「真的读写系统剪贴板」
//! 才落到后端。这样 Windows 开发机上也能验证同步行为，不必等真麒麟。
//!
//! ## 三个必须做对的地方
//!
//! 1. **防回声**。控制端把远端文本写进本地剪贴板、又被自己的轮询读到，如果原样回发，
//!    两端就会无限互发。做法是记住「最近一次已知的内容」（不论来源是本端还是对端），
//!    内容哈希相同就不再发。
//! 2. **绝不传播「剪贴板被清空」**。X11 上读剪贴板是一次跨进程请求（`XConvertSelection`），
//!    所有者可能不响应、可能超时 —— 那读出来是 `None`。若把 `None` 当成「内容变成了空」，
//!    一次超时就会把对面剪贴板擦掉。所以只同步**非空文本**，`None` 一律当成「没读到」。
//! 3. **大小上限**。X11 的属性写入受单个请求大小限制（约 256 KiB），超了必须走 INCR 分段；
//!    第一版不做 INCR 写入，改为限额 + **如实计数**（[`ClipSync::skipped_oversize`]），
//!    而不是悄悄截断（截断的剪贴板比不同步更坑人）。
//!
//! ## 已知限制（照实写）
//!
//! - 只同步文本。图片、文件列表（`text/uri-list`）一律不同步。
//! - 「清空剪贴板」不传播（见上）。
//! - X11 上超过 [`MAX_TEXT_BYTES`] 的内容不发送；Windows 上同样限额，保持两端行为一致。

use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

/// 单条剪贴板文本的上限（UTF-8 字节）。超过就不同步、只计数。
pub const MAX_TEXT_BYTES: usize = 192 * 1024;

/// 单张剪贴板 PNG 图片的上限（字节）。
pub const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;

/// 单次剪贴板文件/文件夹复制的总字节上限。
pub const MAX_FILES_BYTES: u64 = 512 * 1024 * 1024;

/// 单次剪贴板文件/文件夹复制的条目上限。
pub const MAX_FILES_COUNT: usize = 10_000;

/// 本地剪贴板的轮询间隔。
///
/// Windows 上优先走 `GetClipboardSequenceNumber()` 零锁快路径；300ms 让 Ctrl+C 后切到对端立刻 Ctrl+V 更跟手。
pub const POLL_INTERVAL: Duration = Duration::from_millis(300);

/// PNG 文件魔数。
pub const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// 剪贴板承载的内容种类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipContent {
    Text(String),
    ImagePng(Vec<u8>),
    Files(Vec<PathBuf>),
}

/// 剪贴板后端。
///
/// 所有方法都允许失败 —— 剪贴板是「尽力而为」的系统资源：X11 上没有桌面、
/// Windows 上被别的程序占着，都可能读写不了。失败**不算错误**，但后端要如实报出来。
pub trait Clipboard: Send {
    /// 后端名，用于日志（`x11` / `win32` / `none`）。
    fn name(&self) -> &'static str;

    /// 是否真的能读写剪贴板。`false` 时两端都不该声明 `Cap::Clipboard`。
    fn available(&self) -> bool;

    /// **真开一次剪贴板**，回答「现在能不能用」。
    ///
    /// 与 [`Clipboard::available`] 的区别：那个只回答「平台/后端支持吗」。
    /// Windows 上会话被策略拦、或别的程序长期占着剪贴板时，`available` 为真而
    /// 读写全失败 —— 现场表现是「发送 0」却查不出原因。声明能力前必须先 `probe`。
    fn probe(&mut self) -> Result<(), String> {
        if self.available() {
            Ok(())
        } else {
            Err(format!("{} 后端不可用", self.name()))
        }
    }

    /// 最近一次读写失败的原因（成功时清空）。默认不报告。
    ///
    /// 读侧尤其需要它：`get_text` 返回 `None` 既可能是「剪贴板是空的」，
    /// 也可能是「打不开」。两者混在一起，「发送 0」就永远说不清。
    fn last_error(&self) -> Option<String> {
        None
    }

    /// 读当前文本。`None` = 读不到（不是「剪贴板是空的」）。
    fn get_text(&mut self) -> Option<String>;

    /// 写入文本。返回 `Err` 表示本端写不进去（对面内容不会丢，只是这台机器粘不了）。
    fn set_text(&mut self, text: &str) -> Result<(), String>;

    /// 读取当前富剪贴板内容（优先级：文件列表 > 图片 > 文本）。
    /// 默认仅回落到 [`Clipboard::get_text`]，以保持既有 mock 零改动兼容。
    fn get_content(&mut self) -> Option<ClipContent> {
        self.get_text().map(ClipContent::Text)
    }

    /// 轮询当前富剪贴板内容。`force=false` 时平台后端可借助序号跳过无变化读取。
    fn poll_content(&mut self, _force: bool) -> Option<ClipContent> {
        self.get_content()
    }

    /// 写入 PNG 图片到本机剪贴板。
    fn set_image_png(&mut self, _png: &[u8]) -> Result<(), String> {
        Err(format!("{} 后端暂不支持写入图片", self.name()))
    }

    /// 写入文件/文件夹路径列表到本机剪贴板。
    fn set_files(&mut self, _paths: &[PathBuf]) -> Result<(), String> {
        Err(format!("{} 后端暂不支持写入文件列表", self.name()))
    }
}

/// 没有剪贴板后端（无桌面 / 非 X11 会话 / 关闭了该功能）。
///
/// **报错而不是装作成功**：和 `NullSink` 的道理一样，静默吞掉的表现是
/// 「对面复制了，这边粘不出来」，最难查。
pub struct NoClipboard {
    reason: String,
}

impl NoClipboard {
    pub fn new(reason: impl Into<String>) -> Self {
        Self { reason: reason.into() }
    }

    pub fn reason(&self) -> &str {
        &self.reason
    }
}

impl Clipboard for NoClipboard {
    fn name(&self) -> &'static str {
        "none"
    }

    fn available(&self) -> bool {
        false
    }

    fn probe(&mut self) -> Result<(), String> {
        Err(self.reason.clone())
    }

    fn get_text(&mut self) -> Option<String> {
        None
    }

    fn set_text(&mut self, _text: &str) -> Result<(), String> {
        Err(self.reason.clone())
    }
}

/// 按当前平台挑一个默认后端。
///
/// `display` 只对 X11 有意义（`None` = 用 `$DISPLAY`）；被控端要把采集用的那个
/// 显示号传进来 —— 抓的是哪个桌面，剪贴板就必须是哪个桌面的。
pub fn default_clipboard(display: Option<&str>) -> Box<dyn Clipboard> {
    #[cfg(target_os = "linux")]
    {
        match x11::X11Clipboard::open(display) {
            Ok(c) => return Box::new(c),
            Err(e) => {
                tracing::info!(error = %e, "剪贴板后端不可用（X11），本次会话不同步剪贴板");
                return Box::new(NoClipboard::new(e));
            }
        }
    }
    #[cfg(windows)]
    {
        let _ = display;
        return Box::new(win::WinClipboard::new());
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = display;
        Box::new(NoClipboard::new("当前平台没有剪贴板后端".to_string()))
    }
}

// ───────────────────────────── 去重状态机 ─────────────────────────────

/// 剪贴板同步的纯逻辑：什么时候该发、什么时候该写、什么时候该闭嘴。
///
/// 用法固定为两条路径：
/// - 轮询到本地内容 → [`ClipSync::outbound`]
/// - 收到对端内容 → [`ClipSync::inbound`]
///
/// 两者都会更新「已知内容」，所以**回声在第二次经过时就消失了**。
#[derive(Debug)]
pub struct ClipSync {
    max_bytes: usize,
    /// 最近一次已知内容的指纹（已做换行归一化）。
    known: Option<u64>,
    /// 因为超限没同步的次数（排障时看这个数，而不是猜）。
    pub skipped_oversize: u64,
    /// 因为内容为空（含只有 `\0`）被跳过的次数。
    pub skipped_empty: u64,
    /// 因为与已知内容相同而跳过的次数（正常运行时这个数会随轮询平稳增长）。
    pub skipped_same: u64,
}

impl Default for ClipSync {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipSync {
    pub fn new() -> Self {
        Self::with_max_bytes(MAX_TEXT_BYTES)
    }

    pub fn with_max_bytes(max_bytes: usize) -> Self {
        Self { max_bytes, known: None, skipped_oversize: 0, skipped_empty: 0, skipped_same: 0 }
    }

    /// 先记住一段内容（例如会话开始时本地已有的剪贴板），避免刚连上就把历史内容推过去。
    pub fn note(&mut self, text: &str) {
        self.known = Some(fingerprint(text));
    }

    /// 记住任意富剪贴板内容，避免写回本地后被轮询当成新内容回发。
    pub fn note_content(&mut self, content: &ClipContent) {
        self.known = Some(content_fingerprint(content));
    }

    /// 记住一张刚写入本机剪贴板的 PNG 图片。
    pub fn note_image(&mut self, png: &[u8]) {
        self.known = Some(image_fingerprint(png));
    }

    /// 记住一组刚写入本机剪贴板的文件/文件夹路径。
    pub fn note_files(&mut self, paths: &[PathBuf]) {
        self.known = Some(files_fingerprint(paths));
    }

    /// 本地富剪贴板内容 → 需要发给对端的新内容（`None` = 跳过或无变化）。
    pub fn outbound_content(&mut self, content: Option<ClipContent>) -> Option<ClipContent> {
        let content = content?;
        match content {
            ClipContent::Text(t) => self.outbound(Some(&t)).map(ClipContent::Text),
            ClipContent::ImagePng(png) => {
                if png.is_empty() {
                    self.skipped_empty += 1;
                    return None;
                }
                if png.len() > MAX_IMAGE_BYTES {
                    self.skipped_oversize += 1;
                    tracing::debug!(
                        bytes = png.len(),
                        cap = MAX_IMAGE_BYTES,
                        "剪贴板图片超过上限，不同步"
                    );
                    return None;
                }
                let fp = image_fingerprint(&png);
                if self.known == Some(fp) {
                    self.skipped_same += 1;
                    return None;
                }
                self.known = Some(fp);
                Some(ClipContent::ImagePng(png))
            }
            ClipContent::Files(paths) => {
                if paths.is_empty() {
                    self.skipped_empty += 1;
                    return None;
                }
                let fp = files_fingerprint(&paths);
                if self.known == Some(fp) {
                    self.skipped_same += 1;
                    return None;
                }
                self.known = Some(fp);
                Some(ClipContent::Files(paths))
            }
        }
    }

    /// 本地剪贴板当前内容 → 要发给对端的文本（`None` = 不用发）。
    pub fn outbound(&mut self, text: Option<&str>) -> Option<String> {
        let Some(t) = text else { return None }; // 读不到 ≠ 被清空
        self.decide(t).map(|s| s.to_string())
    }

    /// 收到的对端文本 → 要写进本端剪贴板的文本（`None` = 不用写）。
    ///
    /// 与 [`ClipSync::outbound`] 共用同一份「已知内容」，所以「写进去之后又被轮询读到」
    /// 这一圈不会回发。
    pub fn inbound(&mut self, text: &str) -> Option<String> {
        self.decide(text).map(|s| s.to_string())
    }

    /// 核心判定。返回 `Some(规范化后的文本)` 表示「这是一次真正的新内容」。
    fn decide<'a>(&mut self, text: &'a str) -> Option<&'a str> {
        // 去掉平台附加的结尾 NUL（Windows 的 CF_UNICODETEXT 一定带）。
        let text = text.trim_end_matches('\0');
        if text.is_empty() {
            self.skipped_empty += 1;
            return None;
        }
        if text.len() > self.max_bytes {
            self.skipped_oversize += 1;
            tracing::debug!(
                bytes = text.len(),
                cap = self.max_bytes,
                "剪贴板内容超过上限，不同步"
            );
            return None;
        }
        let fp = fingerprint(text);
        if self.known == Some(fp) {
            self.skipped_same += 1;
            return None;
        }
        self.known = Some(fp);
        Some(text)
    }

    /// 会话结束时的统计（两端都会打印这个，作为「真的同步过」的证据）。
    pub fn skipped(&self) -> (u64, u64, u64) {
        (self.skipped_oversize, self.skipped_empty, self.skipped_same)
    }
}

/// 轮询驱动的一拍：**第一拍只记录，不发送**。
///
/// 为什么需要它：会话一连上就读到本机剪贴板的内容，如果直接推过去，
/// 就会把对面正在用的剪贴板覆盖成「我这边的历史内容」—— 用户会以为对方乱粘东西。
/// 所以第一拍只把当前内容记为「已知」，之后只有**真的变化**才同步。
///
/// `armed` 由调用方持有（每端一个），第一次调用后置 `true`。
pub fn poll_outbound(sync: &mut ClipSync, cur: Option<&str>, armed: &mut bool) -> Option<String> {
    if !*armed {
        *armed = true;
        if let Some(t) = cur {
            sync.note(t);
        }
        return None;
    }
    sync.outbound(cur)
}

/// 内容指纹：FNV-1a 64，带域分隔符避免不同类型碰撞。
/// 文本丢掉 `\r` 以打破 Windows (`\r\n`) 与 X11 (`\n`) 的回声循环。
struct Fnv64(u64);

impl Fnv64 {
    fn new(domain: u8) -> Self {
        let mut h = Self(0xcbf2_9ce4_8422_2325);
        h.byte(domain);
        h
    }

    #[inline]
    fn byte(&mut self, b: u8) {
        self.0 ^= b as u64;
        self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
    }

    fn bytes(&mut self, data: &[u8]) {
        for b in data {
            self.byte(*b);
        }
    }

    fn finish(self) -> u64 {
        self.0
    }
}

fn fingerprint(s: &str) -> u64 {
    let mut h = Fnv64::new(b'T');
    for b in s.as_bytes() {
        if *b == b'\r' {
            continue;
        }
        h.byte(*b);
    }
    h.finish()
}

fn image_fingerprint(png: &[u8]) -> u64 {
    let mut h = Fnv64::new(b'I');
    h.bytes(&(png.len() as u64).to_le_bytes());
    h.bytes(png);
    h.finish()
}

fn files_fingerprint(paths: &[PathBuf]) -> u64 {
    let mut items: Vec<String> = paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
    items.sort();
    let mut h = Fnv64::new(b'F');
    for s in items {
        h.bytes(&(s.len() as u64).to_le_bytes());
        h.bytes(s.as_bytes());
        if let Ok(meta) = std::fs::symlink_metadata(&s) {
            h.byte(u8::from(meta.is_dir()));
            h.bytes(&meta.len().to_le_bytes());
            let nanos = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            h.bytes(&nanos.to_le_bytes());
        }
        h.byte(0);
    }
    h.finish()
}

fn content_fingerprint(content: &ClipContent) -> u64 {
    match content {
        ClipContent::Text(t) => fingerprint(t.trim_end_matches('\0')),
        ClipContent::ImagePng(png) => image_fingerprint(png),
        ClipContent::Files(paths) => files_fingerprint(paths),
    }
}

/// 轮询驱动的富剪贴板一拍：第一拍只记录基线，绝不向对端推送历史剪贴板内容。
pub fn poll_outbound_content(
    sync: &mut ClipSync,
    cur: Option<ClipContent>,
    armed: &mut bool,
) -> Option<ClipContent> {
    if !*armed {
        *armed = true;
        if let Some(c) = cur {
            sync.note_content(&c);
        }
        return None;
    }
    sync.outbound_content(cur)
}

/// 跨平台纯函数编解码：DIB ↔ PNG、`DROPFILES`、`file://` URI 列表。
pub mod codec {
    use super::*;

    const BI_RGB: u32 = 0;
    const BI_BITFIELDS: u32 = 3;

    #[inline]
    fn rd_u16(buf: &[u8], off: usize) -> Result<u16, String> {
        let s = buf.get(off..off + 2).ok_or_else(|| "DIB 头部过短".to_string())?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }

    #[inline]
    fn rd_u32(buf: &[u8], off: usize) -> Result<u32, String> {
        let s = buf.get(off..off + 4).ok_or_else(|| "DIB 头部过短".to_string())?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    #[inline]
    fn rd_i32(buf: &[u8], off: usize) -> Result<i32, String> {
        let s = buf.get(off..off + 4).ok_or_else(|| "DIB 头部过短".to_string())?;
        Ok(i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    /// 将 Windows `CF_DIB`（`BITMAPINFOHEADER` 起）编码为 PNG 字节。
    /// 支持 24-bit BGR 与 32-bit BGRA（`BI_RGB` / `BI_BITFIELDS`）、正高底朝上与负高顶朝下，
    /// 并自动修复 32-bit 全零 alpha（常见于 Windows 截图/老 GDI 工具）。
    pub fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>, String> {
        if dib.len() < 40 {
            return Err("DIB 数据长度不足 40 字节".to_string());
        }
        let header_size = rd_u32(dib, 0)? as usize;
        if header_size < 40 || header_size > dib.len() {
            return Err(format!("不支持的 DIB 头部大小: {header_size}"));
        }
        let width_i = rd_i32(dib, 4)?;
        let height_i = rd_i32(dib, 8)?;
        let planes = rd_u16(dib, 12)?;
        let bpp = rd_u16(dib, 14)?;
        let compression = rd_u32(dib, 16)?;
        let colors_used = rd_u32(dib, 32)? as usize;

        if planes != 1 || width_i <= 0 || height_i == 0 {
            return Err(format!("无效的 DIB 尺寸/平面: w={width_i} h={height_i} planes={planes}"));
        }
        if compression != BI_RGB && compression != BI_BITFIELDS {
            return Err(format!("不支持的 DIB 压缩格式: {compression}"));
        }
        if bpp != 24 && bpp != 32 {
            return Err(format!("暂不支持的 DIB 位深: {bpp}"));
        }

        let width = width_i as usize;
        let top_down = height_i < 0;
        let height = height_i.unsigned_abs() as usize;
        if width > 16_384 || height > 16_384 {
            return Err(format!("DIB 分辨率过大: {width}x{height}"));
        }

        let mask_bytes = if compression == BI_BITFIELDS && header_size == 40 {
            12usize
        } else {
            0usize
        };
        let palette_bytes = if colors_used > 0 {
            colors_used.checked_mul(4).ok_or_else(|| "DIB 调色板溢出".to_string())?
        } else {
            0usize
        };
        let pixel_off = header_size
            .checked_add(mask_bytes)
            .and_then(|v| v.checked_add(palette_bytes))
            .ok_or_else(|| "DIB 像素偏移溢出".to_string())?;

        let bpp_bytes = (bpp / 8) as usize;
        let raw_row = width.checked_mul(bpp_bytes).ok_or_else(|| "DIB 行宽溢出".to_string())?;
        let stride = (raw_row + 3) & !3;
        let needed = pixel_off
            .checked_add(stride.checked_mul(height).ok_or_else(|| "DIB 尺寸溢出".to_string())?)
            .ok_or_else(|| "DIB 总大小溢出".to_string())?;
        if dib.len() < needed {
            return Err(format!("DIB 像素数据被截断: got={} need={needed}", dib.len()));
        }

        let pixels = &dib[pixel_off..needed];
        let mut rgba = vec![0u8; width * height * 4];
        let mut any_nonzero_alpha = bpp == 24;

        for y in 0..height {
            let src_y = if top_down { y } else { height - 1 - y };
            let src_row = &pixels[src_y * stride..src_y * stride + raw_row];
            let dst_row = &mut rgba[y * width * 4..(y + 1) * width * 4];
            if bpp == 24 {
                for x in 0..width {
                    let s = x * 3;
                    let d = x * 4;
                    dst_row[d] = src_row[s + 2];
                    dst_row[d + 1] = src_row[s + 1];
                    dst_row[d + 2] = src_row[s];
                    dst_row[d + 3] = 255;
                }
            } else {
                for x in 0..width {
                    let s = x * 4;
                    let d = x * 4;
                    let a = src_row[s + 3];
                    if a != 0 {
                        any_nonzero_alpha = true;
                    }
                    dst_row[d] = src_row[s + 2];
                    dst_row[d + 1] = src_row[s + 1];
                    dst_row[d + 2] = src_row[s];
                    dst_row[d + 3] = a;
                }
            }
        }

        // 部分 Windows 工具写入 32-bit BI_RGB 时把 alpha 全留 0，不修正会变成全透明图。
        if bpp == 32 && compression == BI_RGB && !any_nonzero_alpha {
            for px in rgba.chunks_exact_mut(4) {
                px[3] = 255;
            }
        }

        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, width as u32, height as u32);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().map_err(|e| format!("PNG 写头失败: {e}"))?;
            writer.write_image_data(&rgba).map_err(|e| format!("PNG 编码失败: {e}"))?;
        }
        Ok(out)
    }

    /// 将 PNG 字节解码为 Windows `CF_DIB`（40 字节 `BITMAPINFOHEADER` + 底朝上 32-bit BGRA）。
    pub fn png_to_dib(png_bytes: &[u8]) -> Result<Vec<u8>, String> {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = decoder.read_info().map_err(|e| format!("PNG 解析失败: {e}"))?;
        let buf_len = reader
            .output_buffer_size()
            .ok_or_else(|| "无法计算 PNG 解码缓冲大小".to_string())?;
        let mut buf = vec![0u8; buf_len];
        let info = reader.next_frame(&mut buf).map_err(|e| format!("PNG 解码失败: {e}"))?;
        let width = info.width as usize;
        let height = info.height as usize;
        if width == 0 || height == 0 || width > 16_384 || height > 16_384 {
            return Err(format!("无效的 PNG 尺寸: {width}x{height}"));
        }
        let src = &buf[..info.buffer_size()];
        let img_bytes = width
            .checked_mul(height)
            .and_then(|v| v.checked_mul(4))
            .ok_or_else(|| "DIB 输出溢出".to_string())?;
        let mut out = Vec::with_capacity(40 + img_bytes);
        out.extend_from_slice(&40u32.to_le_bytes()); // biSize
        out.extend_from_slice(&(width as i32).to_le_bytes()); // biWidth
        out.extend_from_slice(&(height as i32).to_le_bytes()); // biHeight (positive = bottom-up)
        out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
        out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
        out.extend_from_slice(&BI_RGB.to_le_bytes()); // biCompression
        out.extend_from_slice(&(img_bytes as u32).to_le_bytes()); // biSizeImage
        out.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
        out.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
        out.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
        out.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

        let base = out.len();
        out.resize(base + img_bytes, 0);
        let stride = width * 4;

        match info.color_type {
            png::ColorType::Rgba => {
                for y in 0..height {
                    let srow = &src[y * stride..(y + 1) * stride];
                    let dy = height - 1 - y;
                    let drow = &mut out[base + dy * stride..base + (dy + 1) * stride];
                    for x in 0..width {
                        let i = x * 4;
                        drow[i] = srow[i + 2];
                        drow[i + 1] = srow[i + 1];
                        drow[i + 2] = srow[i];
                        drow[i + 3] = srow[i + 3];
                    }
                }
            }
            png::ColorType::Rgb => {
                for y in 0..height {
                    let srow = &src[y * width * 3..(y + 1) * width * 3];
                    let dy = height - 1 - y;
                    let drow = &mut out[base + dy * stride..base + (dy + 1) * stride];
                    for x in 0..width {
                        let s = x * 3;
                        let d = x * 4;
                        drow[d] = srow[s + 2];
                        drow[d + 1] = srow[s + 1];
                        drow[d + 2] = srow[s];
                        drow[d + 3] = 255;
                    }
                }
            }
            png::ColorType::GrayscaleAlpha => {
                for y in 0..height {
                    let srow = &src[y * width * 2..(y + 1) * width * 2];
                    let dy = height - 1 - y;
                    let drow = &mut out[base + dy * stride..base + (dy + 1) * stride];
                    for x in 0..width {
                        let g = srow[x * 2];
                        let a = srow[x * 2 + 1];
                        let d = x * 4;
                        drow[d] = g;
                        drow[d + 1] = g;
                        drow[d + 2] = g;
                        drow[d + 3] = a;
                    }
                }
            }
            png::ColorType::Grayscale => {
                for y in 0..height {
                    let srow = &src[y * width..(y + 1) * width];
                    let dy = height - 1 - y;
                    let drow = &mut out[base + dy * stride..base + (dy + 1) * stride];
                    for x in 0..width {
                        let g = srow[x];
                        let d = x * 4;
                        drow[d] = g;
                        drow[d + 1] = g;
                        drow[d + 2] = g;
                        drow[d + 3] = 255;
                    }
                }
            }
            other => return Err(format!("不支持的 PNG 像素格式: {other:?}")),
        }
        Ok(out)
    }

    fn strip_win_verbatim_prefix(s: &str) -> &str {
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            // Keep UNC handling conservative; callers rarely pass verbatim UNC here.
            return rest;
        }
        s.strip_prefix(r"\\?\").unwrap_or(s)
    }

    /// 编码 Windows `CF_HDROP` 的 `DROPFILES` 结构（Unicode UTF-16LE + 双 NUL 结尾）。
    pub fn encode_dropfiles(paths: &[PathBuf]) -> Vec<u8> {
        let mut out = Vec::with_capacity(24 + paths.len() * 64);
        out.extend_from_slice(&20u32.to_le_bytes()); // pFiles offset
        out.extend_from_slice(&0i32.to_le_bytes()); // pt.x
        out.extend_from_slice(&0i32.to_le_bytes()); // pt.y
        out.extend_from_slice(&0u32.to_le_bytes()); // fNC
        out.extend_from_slice(&1u32.to_le_bytes()); // fWide = TRUE (UTF-16LE)
        for p in paths {
            let raw = p.to_string_lossy();
            let clean = strip_win_verbatim_prefix(&raw);
            if clean.is_empty() {
                continue;
            }
            for u in clean.encode_utf16() {
                out.extend_from_slice(&u.to_le_bytes());
            }
            out.extend_from_slice(&0u16.to_le_bytes());
        }
        out.extend_from_slice(&0u16.to_le_bytes()); // final double-NUL
        out
    }

    /// 解码 Windows `CF_HDROP` 的 `DROPFILES` 结构（兼容 Unicode 与 ANSI）。
    pub fn decode_dropfiles(buf: &[u8]) -> Vec<PathBuf> {
        if buf.len() < 20 {
            return Vec::new();
        }
        let p_files = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        let f_wide = u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]) != 0;
        if p_files >= buf.len() {
            return Vec::new();
        }
        let data = &buf[p_files..];
        let mut out = Vec::new();
        if f_wide {
            let mut cur = Vec::new();
            let mut i = 0usize;
            while i + 1 < data.len() {
                let u = u16::from_le_bytes([data[i], data[i + 1]]);
                i += 2;
                if u == 0 {
                    if cur.is_empty() {
                        break;
                    }
                    out.push(PathBuf::from(String::from_utf16_lossy(&cur)));
                    cur.clear();
                } else {
                    cur.push(u);
                }
            }
            if !cur.is_empty() {
                out.push(PathBuf::from(String::from_utf16_lossy(&cur)));
            }
        } else {
            for part in data.split(|&b| b == 0) {
                if part.is_empty() {
                    break;
                }
                out.push(PathBuf::from(String::from_utf8_lossy(part).into_owned()));
            }
        }
        out
    }

    fn percent_encode_path(path: &Path) -> String {
        let s = path.to_string_lossy();
        let mut out = String::with_capacity(s.len() + 16);
        for &b in s.as_bytes() {
            let safe = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~');
            if safe {
                out.push(b as char);
            } else {
                out.push('%');
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
        }
        out
    }

    fn percent_decode(s: &str) -> Vec<u8> {
        let bytes = s.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                let hex_val = |c: u8| -> Option<u8> {
                    match c {
                        b'0'..=b'9' => Some(c - b'0'),
                        b'a'..=b'f' => Some(c - b'a' + 10),
                        b'A'..=b'F' => Some(c - b'A' + 10),
                        _ => None,
                    }
                };
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        }
        out
    }

    /// 编码 X11 `text/uri-list`（`file://` URI，`\r\n` 分隔）。
    pub fn encode_uri_list(paths: &[PathBuf]) -> String {
        let mut lines = Vec::with_capacity(paths.len());
        for p in paths {
            let enc = percent_encode_path(p);
            if enc.starts_with('/') {
                lines.push(format!("file://{enc}"));
            } else {
                lines.push(format!("file:///{enc}"));
            }
        }
        let mut out = lines.join("\r\n");
        if !out.is_empty() {
            out.push_str("\r\n");
        }
        out
    }

    /// 编码 GTK/UKUI/GNOME 文件管理器识别的 `x-special/gnome-copied-files`。
    pub fn encode_gnome_copied_files(paths: &[PathBuf]) -> String {
        let mut lines = Vec::with_capacity(paths.len() + 1);
        lines.push("copy".to_string());
        for p in paths {
            let enc = percent_encode_path(p);
            if enc.starts_with('/') {
                lines.push(format!("file://{enc}"));
            } else {
                lines.push(format!("file:///{enc}"));
            }
        }
        lines.join("\n")
    }

    /// 解码 `text/uri-list` 或 `x-special/gnome-copied-files` 为本地路径列表。
    pub fn decode_uri_list(text: &str) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for raw in text.lines() {
            let line = raw.trim().trim_end_matches('\0');
            if line.is_empty() || line.starts_with('#') || line == "copy" || line == "cut" {
                continue;
            }
            let rest = if let Some(r) = line.strip_prefix("file://localhost/") {
                format!("/{r}")
            } else if let Some(r) = line.strip_prefix("file://") {
                if !r.starts_with('/') {
                    continue;
                }
                r.to_string()
            } else {
                continue;
            };
            let decoded = percent_decode(&rest);
            if let Ok(s) = String::from_utf8(decoded) {
                if !s.is_empty() {
                    out.push(PathBuf::from(s));
                }
            }
        }
        out
    }
}

#[cfg(windows)]
pub mod win;
#[cfg(target_os = "linux")]
pub mod x11;

/// 在 Windows 服务态（`LocalSystem`）下临时模拟活动控制台用户令牌执行闭包；
/// 普通用户进程或其他平台直接执行 `f()`。
pub fn with_active_user_impersonation<R>(f: impl FnOnce() -> R) -> R {
    #[cfg(windows)]
    {
        win::with_active_user_impersonation(f)
    }
    #[cfg(not(windows))]
    {
        f()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_content_is_not_sent_twice() {
        let mut s = ClipSync::new();
        assert_eq!(s.outbound(Some("hello")).as_deref(), Some("hello"));
        assert_eq!(s.outbound(Some("hello")), None, "同一份内容不该重复发送");
        assert_eq!(s.outbound(Some("hello!")).as_deref(), Some("hello!"));
    }

    /// 最关键的一条：远端写进来的内容，被本地轮询再读到，**绝不能回发**。
    #[test]
    fn inbound_text_does_not_echo_back() {
        let mut s = ClipSync::new();
        assert_eq!(s.inbound("对面复制的").as_deref(), Some("对面复制的"));
        // 本地剪贴板已经被写进这段文字，轮询读到的就是它 —— 不能再发一次
        assert_eq!(s.outbound(Some("对面复制的")), None);
    }

    /// Windows 的 CF_UNICODETEXT 会把 `\n` 变 `\r\n`，不能因此变成回声。
    #[test]
    fn crlf_normalisation_breaks_the_echo_loop() {
        let mut s = ClipSync::new();
        assert!(s.inbound("a\nb").is_some());
        assert_eq!(s.outbound(Some("a\r\nb")), None, "换行被平台改写后仍应视为同一份内容");
        // 反向也一样
        let mut s = ClipSync::new();
        assert!(s.outbound(Some("x\r\ny")).is_some());
        assert_eq!(s.inbound("x\ny"), None);
    }

    #[test]
    fn unreadable_clipboard_is_not_treated_as_cleared() {
        let mut s = ClipSync::new();
        assert_eq!(s.outbound(Some("keep me")).as_deref(), Some("keep me"));
        // null = 「没读到」（X11 超时 / 被占用），不是「被清空」
        assert_eq!(s.outbound(None), None);
        // 之后读到同样的内容，也不该再发
        assert_eq!(s.outbound(Some("keep me")), None);
    }

    #[test]
    fn empty_and_nul_only_content_is_skipped() {
        let mut s = ClipSync::new();
        assert_eq!(s.outbound(Some("")), None);
        assert_eq!(s.outbound(Some("\0")), None);
        assert_eq!(s.inbound(""), None);
        assert_eq!(s.skipped_empty, 3);
    }

    #[test]
    fn trailing_nul_is_stripped_before_comparing() {
        let mut s = ClipSync::new();
        assert_eq!(s.outbound(Some("abc\0")).as_deref(), Some("abc"));
        assert_eq!(s.inbound("abc").as_deref().is_some(), false, "带/不带 NUL 是同一份内容");
    }

    #[test]
    fn oversize_is_counted_not_truncated() {
        let mut s = ClipSync::with_max_bytes(8);
        assert!(s.outbound(Some("12345678")).is_some(), "正好等于上限应当可以通过");
        let mut s = ClipSync::with_max_bytes(4);
        assert_eq!(s.outbound(Some("12345")), None, "超限必须整条丢弃，不能截断");
        assert_eq!(s.skipped_oversize, 1);
        // 超限的内容也不能污染「已知内容」：随后一条小的仍要能发出去
        assert!(s.outbound(Some("ok")).is_some());
    }

    #[test]
    fn note_suppresses_initial_push() {
        let mut s = ClipSync::new();
        s.note("连上之前就在剪贴板里的");
        assert_eq!(s.outbound(Some("连上之前就在剪贴板里的")), None);
        assert!(s.outbound(Some("连上之后新复制的")).is_some());
    }

    #[test]
    fn first_poll_arms_without_sending() {
        let mut s = ClipSync::new();
        let mut armed = false;
        // 连上那一刻剪贴板里已有的内容：只记录，绝不推给对面
        assert_eq!(poll_outbound(&mut s, Some("连上之前就在的"), &mut armed), None);
        assert!(armed);
        assert_eq!(poll_outbound(&mut s, Some("连上之前就在的"), &mut armed), None);
        assert_eq!(
            poll_outbound(&mut s, Some("用户真的复制了新东西"), &mut armed).as_deref(),
            Some("用户真的复制了新东西")
        );
        // 第一拍读不到内容时也不能「欠一次发送」：下一次读到的仍视为初始内容
        let mut s = ClipSync::new();
        let mut armed = false;
        assert_eq!(poll_outbound(&mut s, None, &mut armed), None);
        assert_eq!(poll_outbound(&mut s, Some("后来的"), &mut armed).as_deref(), Some("后来的"));
    }

    #[test]
    fn no_clipboard_reports_unavailable_and_refuses_silently_not() {
        let mut c = NoClipboard::new("没有桌面");
        assert!(!c.available());
        assert_eq!(c.name(), "none");
        assert_eq!(c.get_text(), None);
        assert_eq!(c.set_text("x"), Err("没有桌面".to_string()));
    }

    #[test]
    fn rich_sync_dedups_and_avoids_echo_across_types() {
        let mut s = ClipSync::new();
        let mut armed = false;
        let png1 = [PNG_MAGIC.as_slice(), &[1, 2, 3, 4]].concat();
        let png2 = [PNG_MAGIC.as_slice(), &[5, 6, 7, 8]].concat();

        assert_eq!(
            poll_outbound_content(&mut s, Some(ClipContent::ImagePng(png1.clone())), &mut armed),
            None
        );
        assert_eq!(
            poll_outbound_content(&mut s, Some(ClipContent::ImagePng(png1.clone())), &mut armed),
            None
        );
        assert_eq!(
            poll_outbound_content(&mut s, Some(ClipContent::ImagePng(png2.clone())), &mut armed),
            Some(ClipContent::ImagePng(png2.clone()))
        );
        s.note_image(&png2);
        assert_eq!(
            poll_outbound_content(&mut s, Some(ClipContent::ImagePng(png2)), &mut armed),
            None
        );

        let files = vec![PathBuf::from("a.txt"), PathBuf::from("中文/b.bin")];
        assert_eq!(
            poll_outbound_content(&mut s, Some(ClipContent::Files(files.clone())), &mut armed),
            Some(ClipContent::Files(files.clone()))
        );
        s.note_files(&files);
        assert_eq!(
            poll_outbound_content(&mut s, Some(ClipContent::Files(files)), &mut armed),
            None
        );

        let huge = vec![0u8; MAX_IMAGE_BYTES + 1];
        assert_eq!(s.outbound_content(Some(ClipContent::ImagePng(huge))), None);
        assert_eq!(s.skipped_oversize, 1);

        assert_eq!(
            s.outbound_content(Some(ClipContent::Text("hello".into()))),
            Some(ClipContent::Text("hello".into()))
        );
    }

    #[test]
    fn dib_png_roundtrip_and_zero_alpha_fix() {
        // 2x2 32-bit BI_RGB bottom-up DIB with alpha=0 everywhere (classic Win32 screenshot quirk)
        let mut dib = Vec::new();
        dib.extend_from_slice(&40u32.to_le_bytes());
        dib.extend_from_slice(&2i32.to_le_bytes());
        dib.extend_from_slice(&2i32.to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&32u16.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&16u32.to_le_bytes());
        dib.extend_from_slice(&0i32.to_le_bytes());
        dib.extend_from_slice(&0i32.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        // bottom row (B,G,R,A): blue, green
        dib.extend_from_slice(&[255, 0, 0, 0, 0, 255, 0, 0]);
        // top row (B,G,R,A): red, white
        dib.extend_from_slice(&[0, 0, 255, 0, 255, 255, 255, 0]);

        let png = codec::dib_to_png(&dib).expect("dib_to_png failed");
        assert!(png.starts_with(PNG_MAGIC));

        let dib2 = codec::png_to_dib(&png).expect("png_to_dib failed");
        assert_eq!(dib2.len(), 40 + 16);
        // bottom-left pixel should be blue with alpha fixed to 255
        assert_eq!(&dib2[40..44], &[255, 0, 0, 255]);
        // top-left pixel should be red with alpha fixed to 255
        assert_eq!(&dib2[48..52], &[0, 0, 255, 255]);

        // top-down 24-bit DIB (negative height, padded row stride 8 bytes for width=2)
        let mut dib24 = Vec::new();
        dib24.extend_from_slice(&40u32.to_le_bytes());
        dib24.extend_from_slice(&2i32.to_le_bytes());
        dib24.extend_from_slice(&(-2i32).to_le_bytes());
        dib24.extend_from_slice(&1u16.to_le_bytes());
        dib24.extend_from_slice(&24u16.to_le_bytes());
        dib24.extend_from_slice(&0u32.to_le_bytes());
        dib24.extend_from_slice(&16u32.to_le_bytes());
        dib24.extend_from_slice(&0i32.to_le_bytes());
        dib24.extend_from_slice(&0i32.to_le_bytes());
        dib24.extend_from_slice(&0u32.to_le_bytes());
        dib24.extend_from_slice(&0u32.to_le_bytes());
        // top row: red, blue + 2 pad bytes
        dib24.extend_from_slice(&[0, 0, 255, 255, 0, 0, 0, 0]);
        // bottom row: green, white + 2 pad bytes
        dib24.extend_from_slice(&[0, 255, 0, 255, 255, 255, 0, 0]);

        let png24 = codec::dib_to_png(&dib24).expect("24-bit top-down dib_to_png failed");
        let rt24 = codec::png_to_dib(&png24).expect("png_to_dib 24-bit failed");
        // bottom-left = green, top-left = red
        assert_eq!(&rt24[40..44], &[0, 255, 0, 255]);
        assert_eq!(&rt24[48..52], &[0, 0, 255, 255]);
    }

    #[test]
    fn dropfiles_and_uri_list_roundtrip_chinese_paths() {
        let win_paths = vec![
            PathBuf::from(r"D:\测试 目录\安装包 1.exe"),
            PathBuf::from(r"C:\Temp\hello.txt"),
        ];
        let drop = codec::encode_dropfiles(&win_paths);
        assert_eq!(codec::decode_dropfiles(&drop), win_paths);

        let unix_paths = vec![
            PathBuf::from("/home/mis/桌面/文档 1.pdf"),
            PathBuf::from("/tmp/a%b.txt"),
        ];
        let uri_list = codec::encode_uri_list(&unix_paths);
        assert_eq!(codec::decode_uri_list(&uri_list), unix_paths);
        let gnome = codec::encode_gnome_copied_files(&unix_paths);
        assert!(gnome.starts_with("copy\nfile://"));
        assert_eq!(codec::decode_uri_list(&gnome), unix_paths);
    }
}