//! Scaling and BGRA -> NV12 (BT.709, studio range) conversion shared by every encoder
//! backend: on the GPU through the D3D11 video processor, on the CPU for software.

use windows::core::Interface;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::capture::{CapturedFrame, Readback};

/// BGRA pixels of a frame that is not already on the encoder's device.
pub fn frame_pixels<'a>(
    frame: &'a CapturedFrame,
    readback: &'a mut Readback,
) -> Result<(&'a [u8], u32), String> {
    let (bgra, row_pitch) = match frame.texture.as_ref() {
        Some(tex) => readback.read(tex)?,
        None => (frame.bgra.as_slice(), frame.row_pitch),
    };
    Ok((bgra, row_pitch))
}

pub fn check_pixels(bgra: &[u8], row_pitch: u32, width: u32, height: u32) -> Result<(), String> {
    let min_bytes = (row_pitch as usize).saturating_mul(height as usize);
    if (row_pitch as usize) < (width as usize) * 4 || bgra.len() < min_bytes {
        return Err(format!(
            "invalid BGRA frame buffer: len={} pitch={row_pitch} expected_min={min_bytes}",
            bgra.len()
        ));
    }
    Ok(())
}

/// GPU pipeline from a desktop-sized BGRA texture to a ring of encoder-sized NV12 ones.
pub struct Nv12Converter {
    _device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_context: ID3D11VideoContext,
    vp: ID3D11VideoProcessor,
    pub source: ID3D11Texture2D,
    source_view: ID3D11VideoProcessorInputView,
    outputs: Vec<ID3D11Texture2D>,
    views: Vec<ID3D11VideoProcessorOutputView>,
    slot: usize,
    frames: u32,
    src_width: u32,
    src_height: u32,
    readback: Readback,
}

impl Nv12Converter {
    /// `source` is the captured texture when capture and encoder share a device;
    /// otherwise an upload texture is created and filled from system memory.
    pub fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        (src_width, src_height): (u32, u32),
        (width, height): (u32, u32),
        fps: u32,
        source: Option<ID3D11Texture2D>,
    ) -> Result<Self, String> {
        let video_device: ID3D11VideoDevice = device.cast().map_err(|e| format!("{e}"))?;
        let video_context: ID3D11VideoContext = context.cast().map_err(|e| format!("{e}"))?;
        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: fps,
                Denominator: 1,
            },
            InputWidth: src_width,
            InputHeight: src_height,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: fps,
                Denominator: 1,
            },
            OutputWidth: width,
            OutputHeight: height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let vp_enum: ID3D11VideoProcessorEnumerator = unsafe {
            video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|e| format!("CreateVideoProcessorEnumerator: {e}"))?
        };
        let vp: ID3D11VideoProcessor = unsafe {
            video_device
                .CreateVideoProcessor(&vp_enum, 0)
                .map_err(|e| format!("CreateVideoProcessor: {e}"))?
        };
        if let Ok(vc1) = video_context.cast::<ID3D11VideoContext1>() {
            unsafe {
                vc1.VideoProcessorSetStreamColorSpace1(
                    &vp,
                    0,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                vc1.VideoProcessorSetOutputColorSpace1(
                    &vp,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                );
            }
        }
        let src_rect = RECT {
            left: 0,
            top: 0,
            right: src_width as i32,
            bottom: src_height as i32,
        };
        let dst_rect = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        unsafe {
            video_context.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src_rect));
            video_context.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst_rect));
            video_context.VideoProcessorSetOutputTargetRect(&vp, true, Some(&dst_rect));
        }

        let bgra_desc = D3D11_TEXTURE2D_DESC {
            Width: src_width,
            Height: src_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut bgra_tex = source;
        if bgra_tex.is_none() {
            unsafe {
                device
                    .CreateTexture2D(&bgra_desc, None, Some(&mut bgra_tex))
                    .map_err(|e| format!("CreateTexture2D BGRA: {e}"))?;
            }
        }
        let bgra_upload_tex = bgra_tex.unwrap();
        let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut bgra_iv = None;
        unsafe {
            video_device
                .CreateVideoProcessorInputView(
                    &bgra_upload_tex,
                    &vp_enum,
                    &iv_desc,
                    Some(&mut bgra_iv),
                )
                .map_err(|e| format!("CreateVideoProcessorInputView: {e}"))?;
        }
        let bgra_upload_view = bgra_iv.unwrap();

        let mut nv12_textures = Vec::with_capacity(4);
        let mut nv12_views = Vec::with_capacity(4);
        for _ in 0..4 {
            let ndesc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            unsafe {
                device
                    .CreateTexture2D(&ndesc, None, Some(&mut tex))
                    .map_err(|e| format!("CreateTexture2D NV12: {e}"))?;
            }
            let tex = tex.unwrap();
            let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut ov = None;
            unsafe {
                video_device
                    .CreateVideoProcessorOutputView(&tex, &vp_enum, &ov_desc, Some(&mut ov))
                    .map_err(|e| format!("CreateVideoProcessorOutputView: {e}"))?;
            }
            nv12_textures.push(tex);
            nv12_views.push(ov.unwrap());
        }

        Ok(Self {
            _device: device,
            context,
            video_context,
            vp,
            source: bgra_upload_tex,
            source_view: bgra_upload_view,
            outputs: nv12_textures,
            views: nv12_views,
            slot: 0,
            frames: 0,
            src_width,
            src_height,
            readback: Default::default(),
        })
    }

    /// Converts one frame and returns the NV12 texture holding it. The texture is
    /// reused after three more calls.
    pub fn convert(&mut self, frame: &CapturedFrame) -> Result<&ID3D11Texture2D, String> {
        let slot = self.slot;
        self.slot = (self.slot + 1) % self.outputs.len();
        let direct = frame
            .texture
            .as_ref()
            .is_some_and(|d| d.texture == self.source);
        if !direct {
            let (bgra, row_pitch) = frame_pixels(frame, &mut self.readback)?;
            check_pixels(bgra, row_pitch, self.src_width, self.src_height)?;
            unsafe {
                self.context.UpdateSubresource(
                    &self.source,
                    0,
                    None,
                    bgra.as_ptr() as _,
                    row_pitch,
                    0,
                );
            }
        }
        unsafe {
            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: std::mem::ManuallyDrop::new(Some(self.source_view.clone())),
                ..Default::default()
            }];
            let blt = self.video_context.VideoProcessorBlt(
                &self.vp,
                &self.views[slot],
                self.frames,
                &streams,
            );
            let _ = std::mem::ManuallyDrop::take(&mut streams[0].pInputSurface);
            blt.map_err(|e| format!("VideoProcessorBlt: {e}"))?;
            self.context.Flush();
        }
        self.frames = self.frames.wrapping_add(1);
        Ok(&self.outputs[slot])
    }
}

/// Fast BT.709 studio-range BGRA -> NV12 CPU conversion with real scaling (never crops top-left),
/// used only for software H.264 MFT fallback.
pub fn bgra_to_nv12_cpu(
    bgra: &[u8],
    row_pitch: usize,
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    dst: &mut Vec<u8>,
) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }
    let y_size = dst_w * dst_h;
    let uv_size = dst_w * (dst_h / 2);
    dst.resize(y_size + uv_size, 0);
    let (y_plane, uv_plane) = dst.split_at_mut(y_size);

    if src_w == dst_w && src_h == dst_h {
        for y in 0..dst_h {
            let row = &bgra[y * row_pitch..];
            let y_row = &mut y_plane[y * dst_w..(y + 1) * dst_w];
            for x in 0..dst_w {
                let p = x * 4;
                let b = row[p] as i32;
                let g = row[p + 1] as i32;
                let r = row[p + 2] as i32;
                let yv = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
                y_row[x] = yv.clamp(16, 235) as u8;
            }
        }
        for y in (0..dst_h).step_by(2) {
            let row0 = &bgra[y * row_pitch..];
            let row1 = &bgra[(y + 1) * row_pitch..];
            let uv_row = &mut uv_plane[(y / 2) * dst_w..(y / 2 + 1) * dst_w];
            for x in (0..dst_w).step_by(2) {
                let p0 = x * 4;
                let p1 = p0 + 4;
                let b = (row0[p0] as i32 + row0[p1] as i32 + row1[p0] as i32 + row1[p1] as i32 + 2)
                    >> 2;
                let g = (row0[p0 + 1] as i32
                    + row0[p1 + 1] as i32
                    + row1[p0 + 1] as i32
                    + row1[p1 + 1] as i32
                    + 2)
                    >> 2;
                let r = (row0[p0 + 2] as i32
                    + row0[p1 + 2] as i32
                    + row1[p0 + 2] as i32
                    + row1[p1 + 2] as i32
                    + 2)
                    >> 2;
                let u = ((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128;
                let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
                uv_row[x] = u.clamp(16, 240) as u8;
                uv_row[x + 1] = v.clamp(16, 240) as u8;
            }
        }
        return;
    }

    // Center-aligned coordinate mapping across full [0, src_w) x [0, src_h) -> [0, dst_w) x [0, dst_h).
    let map_x = |x: usize| -> usize { (((x * 2 + 1) * src_w) / (dst_w * 2)).min(src_w - 1) };
    let map_y = |y: usize| -> usize { (((y * 2 + 1) * src_h) / (dst_h * 2)).min(src_h - 1) };

    for y in 0..dst_h {
        let sy = map_y(y);
        let row = &bgra[sy * row_pitch..];
        let y_row = &mut y_plane[y * dst_w..(y + 1) * dst_w];
        for x in 0..dst_w {
            let p = map_x(x) * 4;
            let b = row[p] as i32;
            let g = row[p + 1] as i32;
            let r = row[p + 2] as i32;
            let yv = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
            y_row[x] = yv.clamp(16, 235) as u8;
        }
    }
    for y in (0..dst_h).step_by(2) {
        let sy0 = map_y(y);
        let sy1 = map_y((y + 1).min(dst_h - 1));
        let row0 = &bgra[sy0 * row_pitch..];
        let row1 = &bgra[sy1 * row_pitch..];
        let uv_row = &mut uv_plane[(y / 2) * dst_w..(y / 2 + 1) * dst_w];
        for x in (0..dst_w).step_by(2) {
            let p0 = map_x(x) * 4;
            let p1 = map_x((x + 1).min(dst_w - 1)) * 4;
            let b =
                (row0[p0] as i32 + row0[p1] as i32 + row1[p0] as i32 + row1[p1] as i32 + 2) >> 2;
            let g = (row0[p0 + 1] as i32
                + row0[p1 + 1] as i32
                + row1[p0 + 1] as i32
                + row1[p1 + 1] as i32
                + 2)
                >> 2;
            let r = (row0[p0 + 2] as i32
                + row0[p1 + 2] as i32
                + row1[p0 + 2] as i32
                + row1[p1 + 2] as i32
                + 2)
                >> 2;
            let u = ((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128;
            let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
            uv_row[x] = u.clamp(16, 240) as u8;
            uv_row[x + 1] = v.clamp(16, 240) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_to_nv12_cpu_scales_all_four_corners_instead_of_cropping() {
        // 3840x2160 4-quadrant test pattern:
        // top-left = black (0,0,0), top-right = pure green (0,255,0),
        // bottom-left = pure blue (255,0,0), bottom-right = pure white (255,255,255).
        let (src_w, src_h) = (3840usize, 2160usize);
        let (dst_w, dst_h) = (1920usize, 1080usize);
        let row_pitch = src_w * 4;
        let mut bgra = vec![0u8; row_pitch * src_h];
        for y in 0..src_h {
            let bottom = y >= src_h / 2;
            let row = &mut bgra[y * row_pitch..(y + 1) * row_pitch];
            for x in 0..src_w {
                let right = x >= src_w / 2;
                let (b, g, r) = match (bottom, right) {
                    (false, false) => (0u8, 0u8, 0u8),     // black -> Y ~ 16
                    (false, true) => (0u8, 255u8, 0u8),    // green -> Y ~ 173
                    (true, false) => (255u8, 0u8, 0u8),    // blue  -> Y ~ 32
                    (true, true) => (255u8, 255u8, 255u8), // white -> Y ~ 235
                };
                let p = x * 4;
                row[p] = b;
                row[p + 1] = g;
                row[p + 2] = r;
                row[p + 3] = 255;
            }
        }

        let mut nv12 = Vec::new();
        bgra_to_nv12_cpu(&bgra, row_pitch, src_w, src_h, dst_w, dst_h, &mut nv12);
        assert_eq!(nv12.len(), dst_w * dst_h * 3 / 2);

        let y_at = |x: usize, y: usize| nv12[y * dst_w + x];
        let tl = y_at(10, 10);
        let tr = y_at(dst_w - 10, 10);
        let bl = y_at(10, dst_h - 10);
        let br = y_at(dst_w - 10, dst_h - 10);

        assert!(tl <= 20, "top-left should be black (~16), got {tl}");
        assert!(
            (160..=185).contains(&tr),
            "top-right should be green (~173), got {tr}"
        );
        assert!(
            (25..=40).contains(&bl),
            "bottom-left should be blue (~32), got {bl}"
        );
        assert!(br >= 230, "bottom-right should be white (~235), got {br}");
    }
}
