//! 独立光标形状抓取与会话级 Hash 去重缓存。
//!
//! 只在光标形状变化时向控制端下发一次 `H2C::CursorShape`，
//! 同一会话内再次出现已缓存形状时仅发 `w=0, h=0` 的轻量引用帧。

use std::collections::HashSet;

use lanlink_protocol::msg::H2C;

/// 抓到的一帧光标图像（RGBA8888）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorSnapshot {
    pub hash: u64,
    pub w: u16,
    pub h: u16,
    pub hot_x: u16,
    pub hot_y: u16,
    pub rgba: Vec<u8>,
}

/// FNV-1a 64-bit 哈希，用于判定光标形状是否变化。
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// 会话级光标去重器：避免重复发送相同形状，且已发送过的形状仅发引用。
#[derive(Debug, Default)]
pub struct CursorTracker {
    last_hash: Option<u64>,
    sent_hashes: HashSet<u64>,
}

impl CursorTracker {
    pub fn next_msg(&mut self, snap: CursorSnapshot) -> Option<H2C> {
        if self.last_hash == Some(snap.hash) {
            return None;
        }
        self.last_hash = Some(snap.hash);
        if self.sent_hashes.contains(&snap.hash) {
            return Some(H2C::CursorShape {
                hash: snap.hash,
                w: 0,
                h: 0,
                hot_x: snap.hot_x,
                hot_y: snap.hot_y,
                rgba_hex: String::new(),
            });
        }
        if self.sent_hashes.len() >= 64 {
            self.sent_hashes.clear();
        }
        self.sent_hashes.insert(snap.hash);
        let mut rgba_hex = String::with_capacity(snap.rgba.len() * 2);
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for &b in &snap.rgba {
            rgba_hex.push(HEX[(b >> 4) as usize] as char);
            rgba_hex.push(HEX[(b & 0x0f) as usize] as char);
        }
        Some(H2C::CursorShape {
            hash: snap.hash,
            w: snap.w,
            h: snap.h,
            hot_x: snap.hot_x,
            hot_y: snap.hot_y,
            rgba_hex,
        })
    }
}

/// 抓取当前系统桌面可见光标形状。
#[cfg(windows)]
pub fn capture_cursor() -> Option<CursorSnapshot> {
    win_impl::capture()
}

#[cfg(not(windows))]
pub fn capture_cursor() -> Option<CursorSnapshot> {
    None
}

#[cfg(windows)]
mod win_impl {
    use super::{fnv1a64, CursorSnapshot};
    use std::ffi::c_void;

    const CURSOR_SHOWING: u32 = 0x0000_0001;
    const DIB_RGB_COLORS: u32 = 0;
    const BI_RGB: u32 = 0;

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct CursorInfo {
        cb_size: u32,
        flags: u32,
        h_cursor: *mut c_void,
        pt_screen_pos: Point,
    }

    #[repr(C)]
    struct IconInfo {
        f_icon: i32,
        x_hotspot: u32,
        y_hotspot: u32,
        hbm_mask: *mut c_void,
        hbm_color: *mut c_void,
    }

    #[repr(C)]
    struct Bitmap {
        bm_type: i32,
        bm_width: i32,
        bm_height: i32,
        bm_width_bytes: i32,
        bm_planes: u16,
        bm_bits_pixel: u16,
        bm_bits: *mut c_void,
    }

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

    #[link(name = "user32")]
    extern "system" {
        fn GetCursorInfo(pci: *mut CursorInfo) -> i32;
        fn GetIconInfo(hicon: *mut c_void, piconinfo: *mut IconInfo) -> i32;
        fn GetDC(hwnd: *mut c_void) -> *mut c_void;
        fn ReleaseDC(hwnd: *mut c_void, hdc: *mut c_void) -> i32;
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn GetObjectW(h: *mut c_void, c: i32, pv: *mut c_void) -> i32;
        fn GetDIBits(
            hdc: *mut c_void,
            hbm: *mut c_void,
            start: u32,
            c_lines: u32,
            lpv_bits: *mut c_void,
            lpbmi: *mut BitmapInfoHeader,
            usage: u32,
        ) -> i32;
        fn DeleteObject(ho: *mut c_void) -> i32;
    }

    pub(super) fn capture() -> Option<CursorSnapshot> {
        unsafe {
            let mut ci = CursorInfo {
                cb_size: std::mem::size_of::<CursorInfo>() as u32,
                flags: 0,
                h_cursor: std::ptr::null_mut(),
                pt_screen_pos: Point { x: 0, y: 0 },
            };
            if GetCursorInfo(&mut ci) == 0 || (ci.flags & CURSOR_SHOWING) == 0 || ci.h_cursor.is_null() {
                return None;
            }
            let mut ii = IconInfo {
                f_icon: 0,
                x_hotspot: 0,
                y_hotspot: 0,
                hbm_mask: std::ptr::null_mut(),
                hbm_color: std::ptr::null_mut(),
            };
            if GetIconInfo(ci.h_cursor, &mut ii) == 0 {
                return None;
            }
            let res = extract_rgba(&ii);
            if !ii.hbm_mask.is_null() {
                DeleteObject(ii.hbm_mask);
            }
            if !ii.hbm_color.is_null() {
                DeleteObject(ii.hbm_color);
            }
            res
        }
    }

    unsafe fn extract_rgba(ii: &IconInfo) -> Option<CursorSnapshot> {
        let hdc = GetDC(std::ptr::null_mut());
        if hdc.is_null() {
            return None;
        }
        let out = if !ii.hbm_color.is_null() {
            read_color_cursor(hdc, ii)
        } else if !ii.hbm_mask.is_null() {
            read_mono_cursor(hdc, ii)
        } else {
            None
        };
        ReleaseDC(std::ptr::null_mut(), hdc);
        out
    }

    unsafe fn read_color_cursor(hdc: *mut c_void, ii: &IconInfo) -> Option<CursorSnapshot> {
        let mut bm: Bitmap = std::mem::zeroed();
        if GetObjectW(
            ii.hbm_color,
            std::mem::size_of::<Bitmap>() as i32,
            (&mut bm as *mut Bitmap).cast(),
        ) == 0
        {
            return None;
        }
        let w = bm.bm_width;
        let h = bm.bm_height;
        if w <= 0 || h <= 0 || w > 128 || h > 128 {
            return None;
        }
        let mut bmi = BitmapInfoHeader {
            bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
            bi_width: w,
            bi_height: -h,
            bi_planes: 1,
            bi_bit_count: 32,
            bi_compression: BI_RGB,
            bi_size_image: 0,
            bi_x_pels_per_meter: 0,
            bi_y_pels_per_meter: 0,
            bi_clr_used: 0,
            bi_clr_important: 0,
        };
        let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
        let lines = GetDIBits(
            hdc,
            ii.hbm_color,
            0,
            h as u32,
            bgra.as_mut_ptr().cast(),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        if lines == 0 {
            return None;
        }
        // BGRA -> RGBA
        let mut has_alpha = false;
        for px in bgra.chunks_exact_mut(4) {
            px.swap(0, 2);
            if px[3] != 0 {
                has_alpha = true;
            }
        }
        if !has_alpha {
            for px in bgra.chunks_exact_mut(4) {
                px[3] = 255;
            }
        }
        let w16 = w as u16;
        let h16 = h as u16;
        let hot_x = (ii.x_hotspot as u16).min(w16.saturating_sub(1));
        let hot_y = (ii.y_hotspot as u16).min(h16.saturating_sub(1));
        let hash = fnv1a64(&bgra) ^ ((hot_x as u64) << 16) ^ (hot_y as u64);
        Some(CursorSnapshot { hash, w: w16, h: h16, hot_x, hot_y, rgba: bgra })
    }

    unsafe fn read_mono_cursor(hdc: *mut c_void, ii: &IconInfo) -> Option<CursorSnapshot> {
        let mut bm: Bitmap = std::mem::zeroed();
        if GetObjectW(
            ii.hbm_mask,
            std::mem::size_of::<Bitmap>() as i32,
            (&mut bm as *mut Bitmap).cast(),
        ) == 0
        {
            return None;
        }
        let w = bm.bm_width;
        let full_h = bm.bm_height;
        let h = full_h / 2;
        if w <= 0 || h <= 0 || w > 128 || h > 128 {
            return None;
        }
        let mut bmi = BitmapInfoHeader {
            bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
            bi_width: w,
            bi_height: -full_h,
            bi_planes: 1,
            bi_bit_count: 32,
            bi_compression: BI_RGB,
            bi_size_image: 0,
            bi_x_pels_per_meter: 0,
            bi_y_pels_per_meter: 0,
            bi_clr_used: 0,
            bi_clr_important: 0,
        };
        let mut buf = vec![0u8; (w as usize) * (full_h as usize) * 4];
        if GetDIBits(
            hdc,
            ii.hbm_mask,
            0,
            full_h as u32,
            buf.as_mut_ptr().cast(),
            &mut bmi,
            DIB_RGB_COLORS,
        ) == 0
        {
            return None;
        }
        let half = (w as usize) * (h as usize) * 4;
        let (and_plane, xor_plane) = buf.split_at(half);
        let mut rgba = vec![0u8; half];
        for i in (0..half).step_by(4) {
            let and_on = and_plane[i] > 127;
            let xor_on = xor_plane[i] > 127;
            match (and_on, xor_on) {
                (false, false) => {
                    rgba[i] = 0;
                    rgba[i + 1] = 0;
                    rgba[i + 2] = 0;
                    rgba[i + 3] = 255;
                }
                (false, true) => {
                    rgba[i] = 255;
                    rgba[i + 1] = 255;
                    rgba[i + 2] = 255;
                    rgba[i + 3] = 255;
                }
                (true, true) => {
                    // 反色光标（如 I-Beam），渲染为高对比白边黑心或纯白
                    rgba[i] = 255;
                    rgba[i + 1] = 255;
                    rgba[i + 2] = 255;
                    rgba[i + 3] = 220;
                }
                (true, false) => {
                    rgba[i + 3] = 0;
                }
            }
        }
        let w16 = w as u16;
        let h16 = h as u16;
        let hot_x = (ii.x_hotspot as u16).min(w16.saturating_sub(1));
        let hot_y = (ii.y_hotspot as u16).min(h16.saturating_sub(1));
        let hash = fnv1a64(&rgba) ^ ((hot_x as u64) << 16) ^ (hot_y as u64);
        Some(CursorSnapshot { hash, w: w16, h: h16, hot_x, hot_y, rgba })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_tracker_dedups_and_caches_shapes() {
        let mut tr = CursorTracker::default();
        let s1 = CursorSnapshot {
            hash: 100,
            w: 2,
            h: 2,
            hot_x: 1,
            hot_y: 1,
            rgba: vec![255; 16],
        };
        let m1 = tr.next_msg(s1.clone()).expect("首次应发送完整光标");
        match m1 {
            H2C::CursorShape { hash, w, h, rgba_hex, .. } => {
                assert_eq!(hash, 100);
                assert_eq!((w, h), (2, 2));
                assert_eq!(rgba_hex.len(), 32);
            }
            _ => panic!("unexpected"),
        }
        // 相同光标不重发
        assert!(tr.next_msg(s1.clone()).is_none());
        // 切换成新光标再切回旧光标 → 旧光标命中缓存只发 w=0 引用
        let s2 = CursorSnapshot { hash: 200, ..s1.clone() };
        assert!(tr.next_msg(s2).is_some());
        let m3 = tr.next_msg(s1).expect("切回已缓存光标应发引用");
        match m3 {
            H2C::CursorShape { hash, w, rgba_hex, .. } => {
                assert_eq!(hash, 100);
                assert_eq!(w, 0);
                assert!(rgba_hex.is_empty());
            }
            _ => panic!("unexpected"),
        }
    }
}
