//! 远程桌面右下角半透明悬浮监控 HUD（纯像素混合绘制，零外部字体依赖）。
//!
//! 展示远端时间、传输协议、实时速率、往返延时、帧率、丢包率、分辨率，
//! 并在出现高延迟/丢包/重连波动时高亮提示用户。

/// 5x7 像素点阵字库（每字节低 5 位为一行，从左到右 bit4..bit0）。
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x11, 0x19, 0x15, 0x13, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x15, 0x0A],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        ':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        '|' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        '%' => [0x18, 0x19, 0x02, 0x04, 0x08, 0x13, 0x03],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        _ => [0x00; 7],
    }
}

/// 混合单像素：alpha 在 0..=255，`fg` / `dst` 均为 `0x00RRGGBB`。
#[inline]
fn blend_pixel(dst: u32, fg: u32, alpha: u32) -> u32 {
    let inv = 255 - alpha;
    let dr = (dst >> 16) & 0xff;
    let dg = (dst >> 8) & 0xff;
    let db = dst & 0xff;
    let fr = (fg >> 16) & 0xff;
    let fg_g = (fg >> 8) & 0xff;
    let fb = fg & 0xff;
    let r = (fr * alpha + dr * inv) / 255;
    let g = (fg_g * alpha + dg * inv) / 255;
    let b = (fb * alpha + db * inv) / 255;
    (r << 16) | (g << 8) | b
}

/// 绘制带圆角的半透明渐进色矩形（用于右下角磨砂悬浮卡）。
fn fill_rounded_card(
    buf: &mut [u32],
    ww: usize,
    wh: usize,
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
    radius: usize,
    border_rgb: u32,
) {
    let x1 = (x0 + w).min(ww);
    let y1 = (y0 + h).min(wh);
    let r2 = (radius * radius) as isize;
    for y in y0..y1 {
        let dy_top = y - y0;
        let dy_bot = y1 - 1 - y;
        let row = y * ww;
        // 顶部稍亮、底部略深的靛蓝半透明磨砂渐变
        let t = (dy_top * 24) / h.max(1);
        let bg_rgb = (0x24u32.saturating_sub(t as u32 / 2) << 16)
            | (0x2Eu32.saturating_sub(t as u32 / 2) << 8)
            | 0x4Au32.saturating_sub(t as u32 / 2);
        for x in x0..x1 {
            let dx_left = x - x0;
            let dx_right = x1 - 1 - x;
            let corner_dist2 = if dx_left < radius && dy_top < radius {
                let cx = (radius - dx_left) as isize;
                let cy = (radius - dy_top) as isize;
                cx * cx + cy * cy
            } else if dx_right < radius && dy_top < radius {
                let cx = (radius - dx_right) as isize;
                let cy = (radius - dy_top) as isize;
                cx * cx + cy * cy
            } else if dx_left < radius && dy_bot < radius {
                let cx = (radius - dx_left) as isize;
                let cy = (radius - dy_bot) as isize;
                cx * cx + cy * cy
            } else if dx_right < radius && dy_bot < radius {
                let cx = (radius - dx_right) as isize;
                let cy = (radius - dy_bot) as isize;
                cx * cx + cy * cy
            } else {
                0
            };
            if corner_dist2 > r2 {
                continue;
            }
            let is_border = dx_left == 0
                || dx_right == 0
                || dy_top == 0
                || dy_bot == 0
                || (corner_dist2 > (radius.saturating_sub(1) * radius.saturating_sub(1)) as isize);
            if is_border {
                buf[row + x] = blend_pixel(buf[row + x], border_rgb, 195);
            } else {
                buf[row + x] = blend_pixel(buf[row + x], bg_rgb, 155);
            }
        }
    }
}

fn draw_text_2x(buf: &mut [u32], ww: usize, wh: usize, mut x: usize, y: usize, text: &str, rgb: u32) {
    for ch in text.chars() {
        if x + 12 >= ww {
            break;
        }
        let g = glyph_5x7(ch);
        for (ry, bits) in g.iter().enumerate() {
            let py = y + ry * 2;
            if py + 1 >= wh {
                break;
            }
            for rx in 0..5 {
                if (bits & (1 << (4 - rx))) != 0 {
                    let px = x + rx * 2;
                    for dy in 0..2 {
                        let row = (py + dy) * ww;
                        buf[row + px] = rgb;
                        buf[row + px + 1] = rgb;
                    }
                }
            }
        }
        x += 12;
    }
}

/// 格式化已建立连接的持续时长（HH:MM:SS）。
pub fn format_elapsed_hms(elapsed_secs: u64) -> String {
    let h = elapsed_secs / 3600;
    let m = (elapsed_secs % 3600) / 60;
    let s = elapsed_secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

pub struct HudData<'a> {
    pub protocol: &'a str,
    pub time_str: &'a str,
    pub res_w: u32,
    pub res_h: u32,
    pub fps: f64,
    pub host_fps: f32,
    pub kbps: f64,
    pub rtt_ms: Option<f64>,
    pub loss_pct: f64,
    pub jitter_msg: Option<&'a str>,
}

/// 将右下角透明性能悬浮卡绘制到 `0RGB` 帧缓冲中。
pub fn draw_bottom_right_hud(buf: &mut [u32], ww: u32, wh: u32, d: &HudData<'_>) {
    let (ww_u, wh_u) = (ww as usize, wh as usize);
    if buf.len() != ww_u * wh_u {
        return;
    }
    let rate = if d.kbps >= 1000.0 {
        format!("{:.1} MBPS", d.kbps / 1000.0)
    } else {
        format!("{:.0} KBPS", d.kbps)
    };
    let rtt = match d.rtt_ms {
        Some(ms) => format!("{ms:.1}MS"),
        None => "--".to_string(),
    };
    let fps_str = if d.host_fps > 0.05 {
        format!("{:.0}/{:.0}", d.fps, d.host_fps)
    } else {
        format!("{:.0}", d.fps)
    };

    let line1 = format!("{} | UP {}", d.protocol, d.time_str);
    let line2 = format!("{}x{} | {} FPS | {}", d.res_w, d.res_h, fps_str, rate);
    let line3 = match d.jitter_msg {
        Some(warn_txt) => format!("RTT {} | LOSS {:.1}% | ! {}", rtt, d.loss_pct, warn_txt),
        None => format!("RTT {} | LOSS {:.1}% | F9:HUD", rtt, d.loss_pct),
    };

    let max_chars = line1.len().max(line2.len()).max(line3.len());
    let pad_x = 14usize;
    let pad_y = 10usize;
    let card_w = (max_chars * 12 + pad_x * 2 + 12).max(252);
    let card_h = 3 * 14 + 2 * 8 + pad_y * 2;
    let margin = 14usize;

    if ww_u < card_w + margin * 2 || wh_u < card_h + margin * 2 {
        return;
    }

    let x0 = ww_u - card_w - margin;
    let y0 = wh_u - card_h - margin;

    // 靛蓝半透明圆角磨砂悬浮卡
    let border_rgb = if d.jitter_msg.is_some() { 0x00FF_7A59 } else { 0x006A_82C8 };
    fill_rounded_card(buf, ww_u, wh_u, x0, y0, card_w, card_h, 8, border_rgb);

    // 左上角在线状态小圆点
    let dot_rgb = if d.jitter_msg.is_some() { 0x00FF_AA55 } else { 0x0046_D38A };
    for dy in 0..6usize {
        let row = (y0 + pad_y + 4 + dy) * ww_u;
        for dx in 0..6usize {
            buf[row + x0 + pad_x + dx] = dot_rgb;
        }
    }

    draw_text_2x(buf, ww_u, wh_u, x0 + pad_x + 12, y0 + pad_y, &line1, 0x00B8_CCFF);
    draw_text_2x(buf, ww_u, wh_u, x0 + pad_x, y0 + pad_y + 22, &line2, 0x00F4_F7FF);
    let c3 = if d.jitter_msg.is_some() { 0x00FF_B266 } else { 0x009E_E6B8 };
    draw_text_2x(buf, ww_u, wh_u, x0 + pad_x, y0 + pad_y + 44, &line3, c3);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_semi_transparent_hud_in_bottom_right() {
        let (ww, wh) = (800u32, 600u32);
        let mut buf = vec![0x00FF_FFFFu32; (ww * wh) as usize];
        let data = HudData {
            protocol: "RELAY+CHACHA20",
            time_str: "14:05:30",
            res_w: 1920,
            res_h: 1080,
            fps: 30.0,
            host_fps: 30.0,
            kbps: 8200.0,
            rtt_ms: Some(24.5),
            loss_pct: 0.2,
            jitter_msg: None,
        };
        draw_bottom_right_hud(&mut buf, ww, wh, &data);
        // 左上角不受影响
        assert_eq!(buf[10 * ww as usize + 10], 0x00FF_FFFF);
        // 右下角区域（边距 14 往内 30px）应被半透明深色覆盖
        let sample = buf[(wh as usize - 30) * ww as usize + (ww as usize - 30)];
        assert_ne!(sample, 0x00FF_FFFF);
    }

    #[test]
    fn skips_drawing_when_window_is_too_small() {
        let mut buf = vec![0x0010_1010u32; 100 * 100];
        let data = HudData {
            protocol: "RELAY+CHACHA20",
            time_str: "14:05:30",
            res_w: 1920,
            res_h: 1080,
            fps: 30.0,
            host_fps: 30.0,
            kbps: 8200.0,
            rtt_ms: Some(24.5),
            loss_pct: 0.0,
            jitter_msg: None,
        };
        draw_bottom_right_hud(&mut buf, 100, 100, &data);
        assert!(buf.iter().all(|&p| p == 0x0010_1010));
    }

    #[test]
    fn formats_connected_elapsed_hms() {
        assert_eq!(format_elapsed_hms(0), "00:00:00");
        assert_eq!(format_elapsed_hms(65), "00:01:05");
        assert_eq!(format_elapsed_hms(3661), "01:01:01");
    }
}
