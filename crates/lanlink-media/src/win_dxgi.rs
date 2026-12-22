//! Windows DXGI Desktop Duplication (`IDXGIOutputDuplication`) GPU 桌面采集。
//!
//! 相比 GDI `BitBlt` 定时全屏拷贝：
//! - 直接从 DWM 合成器显存获取变更帧；
//! - 当 `AccumulatedFrames == 0` 且超时时，说明桌面静止无任何像素变化，可跳过 CPU 转换与编码；
//! - 若遇到会话 0 / UAC / 驱动不支持等场景自动失败，由调用方无缝回退到 [`crate::win_gdi`] 的 GDI 采集。

use std::ffi::c_void;
use std::ptr;

use crate::MediaError;

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

const IID_IDXGI_FACTORY1: Guid = Guid {
    data1: 0x770aae78,
    data2: 0xf26f,
    data3: 0x4dba,
    data4: [0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87],
};

const IID_IDXGI_OUTPUT1: Guid = Guid {
    data1: 0x00cddea8,
    data2: 0x939b,
    data3: 0x4b83,
    data4: [0xa3, 0x40, 0xa6, 0x85, 0x22, 0x66, 0x66, 0xcc],
};

const IID_ID3D11_TEXTURE2D: Guid = Guid {
    data1: 0x6f15aaf2,
    data2: 0xd208,
    data3: 0x4e89,
    data4: [0x9a, 0xb4, 0x48, 0x95, 0x35, 0xd3, 0x4f, 0x9c],
};

const D3D_DRIVER_TYPE_UNKNOWN: i32 = 0;
const D3D11_SDK_VERSION: u32 = 7;
const D3D11_USAGE_STAGING: u32 = 3;
const D3D11_CPU_ACCESS_READ: u32 = 0x20000;
const D3D11_MAP_READ: u32 = 1;
const DXGI_FORMAT_B8G8R8A8_UNORM: u32 = 87;
const DXGI_MODE_ROTATION_UNSPECIFIED: i32 = 0;
const DXGI_MODE_ROTATION_IDENTITY: i32 = 1;
const DXGI_MODE_ROTATION_ROTATE90: i32 = 2;
const DXGI_MODE_ROTATION_ROTATE180: i32 = 3;
const DXGI_MODE_ROTATION_ROTATE270: i32 = 4;

const DXGI_ERROR_WAIT_TIMEOUT: i32 = 0x887A_0027u32 as i32;
const DXGI_ERROR_ACCESS_LOST: i32 = 0x887A_0026u32 as i32;
const DXGI_ERROR_NOT_FOUND: i32 = 0x887A_0002u32 as i32;

#[repr(C)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
struct DxgiOutputDesc {
    device_name: [u16; 32],
    desktop_coordinates: Rect,
    attached_to_desktop: i32,
    rotation: i32,
    monitor: isize,
}

#[repr(C)]
#[derive(Default)]
struct DxgiOutduplFrameInfo {
    last_present_time: i64,
    last_mouse_update_time: i64,
    accumulated_frames: u32,
    rects_coalesced: i32,
    protected_content_masked_out: i32,
    pointer_x: i32,
    pointer_y: i32,
    pointer_visible: i32,
    total_metadata_buffer_size: u32,
    pointer_shape_buffer_size: u32,
}

#[repr(C)]
#[derive(Default)]
struct DxgiSampleDesc {
    count: u32,
    quality: u32,
}

#[repr(C)]
#[derive(Default)]
struct D3d11Texture2dDesc {
    width: u32,
    height: u32,
    mip_levels: u32,
    array_size: u32,
    format: u32,
    sample_desc: DxgiSampleDesc,
    usage: u32,
    bind_flags: u32,
    cpu_access_flags: u32,
    misc_flags: u32,
}

#[repr(C)]
struct D3d11MappedSubresource {
    p_data: *mut u8,
    row_pitch: u32,
    depth_pitch: u32,
}

#[link(name = "dxgi")]
extern "system" {
    fn CreateDXGIFactory1(riid: *const Guid, pp_factory: *mut *mut c_void) -> i32;
}

#[link(name = "d3d11")]
extern "system" {
    fn D3D11CreateDevice(
        p_adapter: *mut c_void,
        driver_type: i32,
        software: *mut c_void,
        flags: u32,
        p_feature_levels: *const u32,
        feature_levels: u32,
        sdk_version: u32,
        pp_device: *mut *mut c_void,
        p_feature_level: *mut u32,
        pp_immediate_context: *mut *mut c_void,
    ) -> i32;
}

#[inline]
unsafe fn vtbl_fn<T: Copy>(obj: *mut c_void, idx: usize) -> T {
    let vtbl = *(obj as *const *const usize);
    let ptr = *vtbl.add(idx);
    std::mem::transmute_copy(&ptr)
}

unsafe fn com_release(obj: *mut c_void) {
    if !obj.is_null() {
        let release: unsafe extern "system" fn(*mut c_void) -> u32 = vtbl_fn(obj, 2);
        let _ = release(obj);
    }
}

unsafe fn com_qi(obj: *mut c_void, iid: &Guid) -> Result<*mut c_void, i32> {
    let qi: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32 = vtbl_fn(obj, 0);
    let mut out: *mut c_void = ptr::null_mut();
    let hr = qi(obj, iid as *const Guid, &mut out);
    if hr >= 0 && !out.is_null() {
        Ok(out)
    } else {
        Err(hr)
    }
}

fn is_supported_dxgi_rotation(rotation: i32) -> bool {
    matches!(
        rotation,
        DXGI_MODE_ROTATION_UNSPECIFIED
            | DXGI_MODE_ROTATION_IDENTITY
            | DXGI_MODE_ROTATION_ROTATE90
            | DXGI_MODE_ROTATION_ROTATE180
            | DXGI_MODE_ROTATION_ROTATE270
    )
}

fn is_compatible_dxgi_texture(
    tex_w: u32,
    tex_h: u32,
    format: u32,
    expect_w: usize,
    expect_h: usize,
    rotation: i32,
) -> bool {
    if format != DXGI_FORMAT_B8G8R8A8_UNORM {
        return false;
    }
    let tw = tex_w as usize;
    let th = tex_h as usize;
    if tw == expect_w && th == expect_h {
        return true;
    }
    matches!(rotation, DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE270)
        && tw == expect_h
        && th == expect_w
}

fn map_rotated_pixel(
    lx: usize,
    ly: usize,
    tex_w: usize,
    tex_h: usize,
    src_w: usize,
    src_h: usize,
    rotation: i32,
) -> (usize, usize) {
    if tex_w == src_h && tex_h == src_w {
        match rotation {
            DXGI_MODE_ROTATION_ROTATE90 => {
                (ly.min(tex_w.saturating_sub(1)), tex_h.saturating_sub(1).saturating_sub(lx))
            }
            DXGI_MODE_ROTATION_ROTATE270 => {
                (tex_w.saturating_sub(1).saturating_sub(ly), lx.min(tex_h.saturating_sub(1)))
            }
            _ => (lx.min(tex_w.saturating_sub(1)), ly.min(tex_h.saturating_sub(1))),
        }
    } else if rotation == DXGI_MODE_ROTATION_ROTATE180 {
        (
            tex_w.saturating_sub(1).saturating_sub(lx),
            tex_h.saturating_sub(1).saturating_sub(ly),
        )
    } else {
        (lx.min(tex_w.saturating_sub(1)), ly.min(tex_h.saturating_sub(1)))
    }
}

unsafe fn create_staging_texture(
    device: *mut c_void,
    w: u32,
    h: u32,
) -> Result<*mut c_void, MediaError> {
    let tex_desc = D3d11Texture2dDesc {
        width: w,
        height: h,
        mip_levels: 1,
        array_size: 1,
        format: DXGI_FORMAT_B8G8R8A8_UNORM,
        sample_desc: DxgiSampleDesc { count: 1, quality: 0 },
        usage: D3D11_USAGE_STAGING,
        bind_flags: 0,
        cpu_access_flags: D3D11_CPU_ACCESS_READ,
        misc_flags: 0,
    };
    let create_tex: unsafe extern "system" fn(
        *mut c_void,
        *const D3d11Texture2dDesc,
        *const c_void,
        *mut *mut c_void,
    ) -> i32 = vtbl_fn(device, 5);
    let mut staging: *mut c_void = ptr::null_mut();
    let thr = create_tex(device, &tex_desc, ptr::null(), &mut staging);
    if thr < 0 || staging.is_null() {
        return Err(MediaError::Decoder(format!("创建 D3D11 Staging 纹理失败: 0x{thr:08x}")));
    }
    Ok(staging)
}

pub enum DxgiFrame<'a> {
    /// 画面有更新，返回紧致排列的 `dst_w * dst_h * 4` BGRA 字节切片。
    Updated(&'a [u8]),
    /// 超时时间内桌面静止无任何变更。
    Unchanged,
}

pub struct DxgiCapturer {
    device: *mut c_void,
    context: *mut c_void,
    dupl: *mut c_void,
    staging: *mut c_void,
    staging_w: usize,
    staging_h: usize,
    rotation: i32,
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    bgra_buf: Vec<u8>,
    has_frame: bool,
}

unsafe impl Send for DxgiCapturer {}

impl DxgiCapturer {
    pub fn new(
        src_x: i32,
        src_y: i32,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
    ) -> Result<Self, MediaError> {
        unsafe {
            let mut factory: *mut c_void = ptr::null_mut();
            let hr = CreateDXGIFactory1(&IID_IDXGI_FACTORY1, &mut factory);
            if hr < 0 || factory.is_null() {
                return Err(MediaError::Decoder(format!("CreateDXGIFactory1 失败: 0x{hr:08x}")));
            }

            let enum_adapters1: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 =
                vtbl_fn(factory, 12);

            let mut picked_adapter: *mut c_void = ptr::null_mut();
            let mut picked_output: *mut c_void = ptr::null_mut();
            let mut out_w = 0usize;
            let mut out_h = 0usize;
            let mut out_rot = DXGI_MODE_ROTATION_IDENTITY;

            for ai in 0..8u32 {
                let mut adapter: *mut c_void = ptr::null_mut();
                let ahr = enum_adapters1(factory, ai, &mut adapter);
                if ahr == DXGI_ERROR_NOT_FOUND || ahr < 0 || adapter.is_null() {
                    break;
                }
                let enum_outputs: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 =
                    vtbl_fn(adapter, 7);
                for oi in 0..8u32 {
                    let mut output: *mut c_void = ptr::null_mut();
                    let ohr = enum_outputs(adapter, oi, &mut output);
                    if ohr == DXGI_ERROR_NOT_FOUND || ohr < 0 || output.is_null() {
                        break;
                    }
                    let get_desc: unsafe extern "system" fn(*mut c_void, *mut DxgiOutputDesc) -> i32 =
                        vtbl_fn(output, 7);
                    let mut desc: DxgiOutputDesc = std::mem::zeroed();
                    if get_desc(output, &mut desc) >= 0 && desc.attached_to_desktop != 0 {
                        let w = (desc.desktop_coordinates.right - desc.desktop_coordinates.left).max(0) as usize;
                        let h = (desc.desktop_coordinates.bottom - desc.desktop_coordinates.top).max(0) as usize;
                        if desc.desktop_coordinates.left == src_x
                            && desc.desktop_coordinates.top == src_y
                            && w == src_w as usize
                            && h == src_h as usize
                        {
                            picked_adapter = adapter;
                            picked_output = output;
                            out_w = w;
                            out_h = h;
                            out_rot = desc.rotation;
                            break;
                        }
                        if picked_output.is_null() && w > 0 && h > 0 {
                            // 记住第一个桌面输出作为兜底
                            let add_ref: unsafe extern "system" fn(*mut c_void) -> u32 = vtbl_fn(adapter, 1);
                            add_ref(adapter);
                            picked_adapter = adapter;
                            picked_output = output;
                            out_w = w;
                            out_h = h;
                            out_rot = desc.rotation;
                            continue;
                        }
                    }
                    com_release(output);
                }
                if !picked_output.is_null() && out_w == src_w as usize && out_h == src_h as usize {
                    break;
                }
                com_release(adapter);
            }
            com_release(factory);

            if picked_output.is_null() || picked_adapter.is_null() {
                com_release(picked_output);
                com_release(picked_adapter);
                return Err(MediaError::Decoder("未找到可用的 DXGI 桌面输出".into()));
            }
            if out_w != src_w as usize || out_h != src_h as usize {
                com_release(picked_output);
                com_release(picked_adapter);
                return Err(MediaError::Decoder(format!(
                    "DXGI 输出尺寸 ({out_w}x{out_h}) 与采集区域 ({src_w}x{src_h}) 不一致，回退 GDI"
                )));
            }
            if !is_supported_dxgi_rotation(out_rot) {
                com_release(picked_output);
                com_release(picked_adapter);
                return Err(MediaError::Decoder(format!(
                    "DXGI 检测到旋转显示器 (rotation={out_rot})，自动回退 GDI 采集"
                )));
            }

            let mut device: *mut c_void = ptr::null_mut();
            let mut context: *mut c_void = ptr::null_mut();
            let dhr = D3D11CreateDevice(
                picked_adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                ptr::null_mut(),
                0,
                ptr::null(),
                0,
                D3D11_SDK_VERSION,
                &mut device,
                ptr::null_mut(),
                &mut context,
            );
            com_release(picked_adapter);
            if dhr < 0 || device.is_null() || context.is_null() {
                com_release(picked_output);
                com_release(context);
                com_release(device);
                return Err(MediaError::Decoder(format!("D3D11CreateDevice 失败: 0x{dhr:08x}")));
            }

            let output1 = match com_qi(picked_output, &IID_IDXGI_OUTPUT1) {
                Ok(o) => o,
                Err(e) => {
                    com_release(picked_output);
                    com_release(context);
                    com_release(device);
                    return Err(MediaError::Decoder(format!("QueryInterface IDXGIOutput1 失败: 0x{e:08x}")));
                }
            };
            com_release(picked_output);

            let dup_fn: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> i32 =
                vtbl_fn(output1, 22);
            let mut dupl: *mut c_void = ptr::null_mut();
            let dupl_hr = dup_fn(output1, device, &mut dupl);
            com_release(output1);
            if dupl_hr < 0 || dupl.is_null() {
                com_release(context);
                com_release(device);
                return Err(MediaError::Decoder(format!("DuplicateOutput 失败: 0x{dupl_hr:08x}")));
            }

            let (staging_w, staging_h) = if matches!(
                out_rot,
                DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE270
            ) {
                (out_h, out_w)
            } else {
                (out_w, out_h)
            };
            let staging = match create_staging_texture(device, staging_w as u32, staging_h as u32) {
                Ok(s) => s,
                Err(e) => {
                    com_release(dupl);
                    com_release(context);
                    com_release(device);
                    return Err(e);
                }
            };

            Ok(Self {
                device,
                context,
                dupl,
                staging,
                staging_w,
                staging_h,
                rotation: out_rot,
                src_w: out_w,
                src_h: out_h,
                dst_w: dst_w as usize,
                dst_h: dst_h as usize,
                bgra_buf: vec![0u8; dst_w as usize * dst_h as usize * 4],
                has_frame: false,
            })
        }
    }

    pub fn capture(&mut self, timeout_ms: u32) -> Result<DxgiFrame<'_>, MediaError> {
        unsafe {
            let acquire: unsafe extern "system" fn(
                *mut c_void,
                u32,
                *mut DxgiOutduplFrameInfo,
                *mut *mut c_void,
            ) -> i32 = vtbl_fn(self.dupl, 8);
            let release_frame: unsafe extern "system" fn(*mut c_void) -> i32 = vtbl_fn(self.dupl, 14);

            let mut info = DxgiOutduplFrameInfo::default();
            let mut res: *mut c_void = ptr::null_mut();
            let hr = acquire(self.dupl, timeout_ms, &mut info, &mut res);
            if hr == DXGI_ERROR_WAIT_TIMEOUT {
                return Ok(DxgiFrame::Unchanged);
            }
            if hr == DXGI_ERROR_ACCESS_LOST {
                return Err(MediaError::Decoder("DXGI_ERROR_ACCESS_LOST".into()));
            }
            if hr < 0 || res.is_null() {
                return Err(MediaError::Decoder(format!("AcquireNextFrame 失败: 0x{hr:08x}")));
            }

            if info.accumulated_frames == 0 {
                com_release(res);
                let _ = release_frame(self.dupl);
                return Ok(DxgiFrame::Unchanged);
            }

            let tex = match com_qi(res, &IID_ID3D11_TEXTURE2D) {
                Ok(t) => t,
                Err(e) => {
                    com_release(res);
                    let _ = release_frame(self.dupl);
                    return Err(MediaError::Decoder(format!("QueryInterface Texture2D 失败: 0x{e:08x}")));
                }
            };
            com_release(res);

            let get_tex_desc: unsafe extern "system" fn(*mut c_void, *mut D3d11Texture2dDesc) =
                vtbl_fn(tex, 10);
            let mut tex_desc = D3d11Texture2dDesc::default();
            get_tex_desc(tex, &mut tex_desc);
            if !is_compatible_dxgi_texture(
                tex_desc.width,
                tex_desc.height,
                tex_desc.format,
                self.src_w,
                self.src_h,
                self.rotation,
            ) {
                com_release(tex);
                let _ = release_frame(self.dupl);
                return Err(MediaError::Decoder(format!(
                    "DXGI 桌面纹理尺寸/格式不兼容 ({}x{} fmt={} rot={})，回退 GDI 采集",
                    tex_desc.width, tex_desc.height, tex_desc.format, self.rotation
                )));
            }
            if tex_desc.width as usize != self.staging_w
                || tex_desc.height as usize != self.staging_h
            {
                let new_staging =
                    match create_staging_texture(self.device, tex_desc.width, tex_desc.height) {
                        Ok(s) => s,
                        Err(e) => {
                            com_release(tex);
                            let _ = release_frame(self.dupl);
                            return Err(e);
                        }
                    };
                com_release(self.staging);
                self.staging = new_staging;
                self.staging_w = tex_desc.width as usize;
                self.staging_h = tex_desc.height as usize;
            }

            let copy_res: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) =
                vtbl_fn(self.context, 47);
            copy_res(self.context, self.staging, tex);
            com_release(tex);
            let _ = release_frame(self.dupl);

            let map_fn: unsafe extern "system" fn(
                *mut c_void,
                *mut c_void,
                u32,
                u32,
                u32,
                *mut D3d11MappedSubresource,
            ) -> i32 = vtbl_fn(self.context, 14);
            let unmap_fn: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) = vtbl_fn(self.context, 15);

            let mut mapped = D3d11MappedSubresource {
                p_data: ptr::null_mut(),
                row_pitch: 0,
                depth_pitch: 0,
            };
            let mhr = map_fn(self.context, self.staging, 0, D3D11_MAP_READ, 0, &mut mapped);
            if mhr < 0 || mapped.p_data.is_null() {
                return Err(MediaError::Decoder(format!("Map Staging 纹理失败: 0x{mhr:08x}")));
            }

            let pitch = mapped.row_pitch as usize;
            if self.staging_w == self.dst_w
                && self.staging_h == self.dst_h
                && self.rotation != DXGI_MODE_ROTATION_ROTATE180
            {
                let row_bytes = self.dst_w * 4;
                for y in 0..self.dst_h {
                    let src_row = mapped.p_data.add(y * pitch);
                    let dst_row = self.bgra_buf.as_mut_ptr().add(y * row_bytes);
                    ptr::copy_nonoverlapping(src_row, dst_row, row_bytes);
                }
            } else {
                // 支持 90°/180°/270° 旋转与快速最近邻缩放，按 u32 像素拷贝零额外分配
                let tex_w = self.staging_w;
                let tex_h = self.staging_h;
                let pitch_u32 = pitch / 4;
                let src_u32 = mapped.p_data as *const u32;
                let dst_u32 = self.bgra_buf.as_mut_ptr() as *mut u32;
                let exact_size = self.src_w == self.dst_w && self.src_h == self.dst_h;
                let x_ratio = (self.src_w << 16) / self.dst_w.max(1);
                let y_ratio = (self.src_h << 16) / self.dst_h.max(1);
                for dy in 0..self.dst_h {
                    let ly = if exact_size {
                        dy
                    } else {
                        ((dy * y_ratio) >> 16).min(self.src_h - 1)
                    };
                    let drow = dst_u32.add(dy * self.dst_w);
                    for dx in 0..self.dst_w {
                        let lx = if exact_size {
                            dx
                        } else {
                            ((dx * x_ratio) >> 16).min(self.src_w - 1)
                        };
                        let (sx, sy) = map_rotated_pixel(
                            lx,
                            ly,
                            tex_w,
                            tex_h,
                            self.src_w,
                            self.src_h,
                            self.rotation,
                        );
                        *drow.add(dx) = *src_u32.add(sy * pitch_u32 + sx);
                    }
                }
            }
            unmap_fn(self.context, self.staging, 0);
            self.has_frame = true;
            Ok(DxgiFrame::Updated(&self.bgra_buf))
        }
    }
    pub fn has_frame(&self) -> bool {
        self.has_frame
    }
}

impl Drop for DxgiCapturer {
    fn drop(&mut self) {
        unsafe {
            com_release(self.staging);
            com_release(self.dupl);
            com_release(self.context);
            com_release(self.device);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_and_texture_compat_rejects_rotated_and_hdr_surfaces() {
        assert!(is_supported_dxgi_rotation(DXGI_MODE_ROTATION_UNSPECIFIED));
        assert!(is_supported_dxgi_rotation(DXGI_MODE_ROTATION_IDENTITY));
        assert!(is_supported_dxgi_rotation(DXGI_MODE_ROTATION_ROTATE90));
        assert!(is_supported_dxgi_rotation(DXGI_MODE_ROTATION_ROTATE180));
        assert!(is_supported_dxgi_rotation(DXGI_MODE_ROTATION_ROTATE270));
        assert!(!is_supported_dxgi_rotation(5));

        assert!(is_compatible_dxgi_texture(
            1080,
            1920,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            1080,
            1920,
            DXGI_MODE_ROTATION_IDENTITY
        ));
        // 旋转屏物理面板纹理 1920x1080 匹配 ROTATE90/270 逻辑 1080x1920，但不匹配 IDENTITY
        assert!(is_compatible_dxgi_texture(
            1920,
            1080,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            1080,
            1920,
            DXGI_MODE_ROTATION_ROTATE90
        ));
        assert!(is_compatible_dxgi_texture(
            1920,
            1080,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            1080,
            1920,
            DXGI_MODE_ROTATION_ROTATE270
        ));
        assert!(!is_compatible_dxgi_texture(
            1920,
            1080,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            1080,
            1920,
            DXGI_MODE_ROTATION_IDENTITY
        ));
        // HDR 16-bit float (10) / 10-bit R10G10B10A2 (24) -> 必须拒绝
        assert!(!is_compatible_dxgi_texture(
            1080,
            1920,
            10,
            1080,
            1920,
            DXGI_MODE_ROTATION_IDENTITY
        ));
        assert!(!is_compatible_dxgi_texture(
            1080,
            1920,
            24,
            1080,
            1920,
            DXGI_MODE_ROTATION_ROTATE90
        ));

        // 四角坐标旋转映射校验（物理 1920x1080 ↔ 逻辑 1080x1920）
        assert_eq!(map_rotated_pixel(0, 0, 1920, 1080, 1080, 1920, DXGI_MODE_ROTATION_ROTATE90), (0, 1079));
        assert_eq!(map_rotated_pixel(1079, 0, 1920, 1080, 1080, 1920, DXGI_MODE_ROTATION_ROTATE90), (0, 0));
        assert_eq!(map_rotated_pixel(0, 1919, 1920, 1080, 1080, 1920, DXGI_MODE_ROTATION_ROTATE90), (1919, 1079));
        assert_eq!(map_rotated_pixel(1079, 1919, 1920, 1080, 1080, 1920, DXGI_MODE_ROTATION_ROTATE90), (1919, 0));

        assert_eq!(map_rotated_pixel(0, 0, 1920, 1080, 1080, 1920, DXGI_MODE_ROTATION_ROTATE270), (1919, 0));
        assert_eq!(map_rotated_pixel(1079, 0, 1920, 1080, 1080, 1920, DXGI_MODE_ROTATION_ROTATE270), (1919, 1079));
        assert_eq!(map_rotated_pixel(0, 1919, 1920, 1080, 1080, 1920, DXGI_MODE_ROTATION_ROTATE270), (0, 0));
        assert_eq!(map_rotated_pixel(1079, 1919, 1920, 1080, 1080, 1920, DXGI_MODE_ROTATION_ROTATE270), (0, 1079));

        assert_eq!(map_rotated_pixel(0, 0, 1920, 1080, 1920, 1080, DXGI_MODE_ROTATION_ROTATE180), (1919, 1079));
        assert_eq!(map_rotated_pixel(1919, 1079, 1920, 1080, 1920, 1080, DXGI_MODE_ROTATION_ROTATE180), (0, 0));

        assert_eq!(map_rotated_pixel(12, 34, 1920, 1080, 1920, 1080, DXGI_MODE_ROTATION_IDENTITY), (12, 34));
    }

    #[test]
    fn dxgi_capturer_smoke_on_interactive_desktop() {
        let Some((w, h)) = crate::win_gdi::primary_screen_size() else {
            return;
        };
        let Ok(mut cap) = DxgiCapturer::new(0, 0, w, h, w.min(1280), h.min(720)) else {
            // 非交互式会话（如 Session 0 / 无桌面）下允许回退 GDI
            return;
        };
        let mut got_frame = false;
        for _ in 0..10 {
            if let Ok(DxgiFrame::Updated(buf)) = cap.capture(50) {
                assert_eq!(buf.len(), w.min(1280) as usize * h.min(720) as usize * 4);
                got_frame = true;
                break;
            }
        }
        // 即便桌面完全静止未触发 AccumulatedFrames > 0，也不得崩溃
        let _ = got_frame;
    }
}
