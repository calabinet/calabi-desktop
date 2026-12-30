//! Video encoding for the remote agent.
//!
//! The rest of the agent sees only [`open`], [`probe_hardware_encoders`] and the
//! [`VideoEncoder`] trait. Each way of reaching an encoder is one [`Backend`] in its own
//! module; scaling and colour conversion are shared (`convert`). A vendor SDK backend
//! (NVENC today, AMF and Quick Sync later) is added by listing it in [`HARDWARE`] ahead
//! of the Media Foundation one, which stays as the fallback for every vendor.
//!
//! Only codecs a backend can actually activate in this Windows session are advertised.

mod convert;
mod mf;
mod nvenc;

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
};

use crate::capture::{CapturedFrame, DesktopTexture};
use crate::protocol::{CodecCapability, Mode};
use crate::worker::Failure;

#[derive(Clone, Copy)]
pub struct EncoderParams<'a> {
    pub codec: &'a str,
    pub profile: &'a str,
    pub src_width: u32,
    pub src_height: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    pub keyframe_seconds: f64,
}

pub struct EncodedPacket {
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub pts_us: u64,
}

/// One open encoder, owned by a single worker thread.
pub trait VideoEncoder {
    fn set_bitrate(&mut self, bitrate: u32);

    /// Encodes one frame. `None` means the encoder wants more input first.
    fn encode_frame(
        &mut self,
        frame: &CapturedFrame,
        pts_us: u64,
        force_key: bool,
        first_output: bool,
    ) -> Result<Option<EncodedPacket>, Failure>;
}

type Open = fn(&EncoderParams, Option<&DesktopTexture>) -> Result<Box<dyn VideoEncoder>, String>;

pub struct Backend {
    pub name: &'static str,
    /// Codecs that activate on this machine now.
    pub codecs: fn() -> Vec<&'static str>,
    pub open: Open,
}

/// Hardware backends in order of preference.
const HARDWARE: &[Backend] = &[nvenc::BACKEND, mf::HARDWARE];
const SOFTWARE: Backend = mf::SOFTWARE;

/// Opens the first backend able to encode these parameters and returns its name.
pub fn open(
    params: &EncoderParams,
    desktop: Option<&DesktopTexture>,
) -> Result<(&'static str, Box<dyn VideoEncoder>), String> {
    open_first(HARDWARE.iter().chain([&SOFTWARE]), params, desktop)
}

fn open_first<'a>(
    backends: impl Iterator<Item = &'a Backend>,
    params: &EncoderParams,
    desktop: Option<&DesktopTexture>,
) -> Result<(&'static str, Box<dyn VideoEncoder>), String> {
    let mut failures = Vec::new();
    for backend in backends {
        match (backend.open)(params, desktop) {
            Ok(encoder) => return Ok((backend.name, encoder)),
            Err(e) => failures.push(format!("{}: {e}", backend.name)),
        }
    }
    Err(failures.join("; "))
}

/// Modes worth advertising, largest first. The product goes up to 4K at 120 fps;
/// whether a machine sustains a mode is not judged here, only whether it takes it.
const CANDIDATE_MODES: [(u32, u32, u32); 7] = [
    (3840, 2160, 120),
    (3840, 2160, 60),
    (2560, 1440, 120),
    (3840, 2160, 30),
    (2560, 1440, 60),
    (1920, 1080, 120),
    (1920, 1080, 60),
];

/// The accepted modes, leaving out any already covered by a larger accepted one.
fn cover_modes(mut accepts: impl FnMut(&Mode) -> bool) -> Vec<Mode> {
    let mut modes: Vec<Mode> = Vec::new();
    for (width, height, fps) in CANDIDATE_MODES {
        let mode = Mode { width, height, fps };
        let covered = modes
            .iter()
            .any(|m| m.width >= width && m.height >= height && m.fps >= fps);
        if !covered && accepts(&mode) {
            modes.push(mode);
        }
    }
    modes
}

/// Whether some hardware backend opens an encoder for this mode.
fn accepts(codec: &str, mode: &Mode) -> bool {
    let params = EncoderParams {
        codec,
        profile: "main",
        src_width: mode.width,
        src_height: mode.height,
        width: mode.width,
        height: mode.height,
        fps: mode.fps,
        bitrate: 20_000_000,
        keyframe_seconds: 10.0,
    };
    HARDWARE.iter().any(|b| (b.open)(&params, None).is_ok())
}

/// What to advertise in CaptureHello.
pub fn probe_hardware_encoders() -> Vec<CodecCapability> {
    let found: Vec<&str> = HARDWARE.iter().flat_map(|b| (b.codecs)()).collect();
    let capability = |codec: &str, acceleration: &str, modes: Vec<Mode>| CodecCapability {
        codec: codec.to_string(),
        profiles: match (codec, acceleration) {
            ("h264", "hardware") => vec!["main".to_string(), "high".to_string()],
            _ => vec!["main".to_string()],
        },
        bit_depths: vec![8],
        chroma: vec!["420".to_string()],
        acceleration: acceleration.to_string(),
        low_latency: true,
        modes,
    };
    let mode = |width, height, fps| Mode { width, height, fps };
    let mut out: Vec<CodecCapability> = ["hevc", "h264"]
        .into_iter()
        .filter(|codec| found.contains(codec))
        .filter_map(|codec| {
            let modes = cover_modes(|mode| accepts(codec, mode));
            (!modes.is_empty()).then(|| capability(codec, "hardware", modes))
        })
        .collect();
    if !out.iter().any(|c| c.codec == "h264") && (SOFTWARE.codecs)().contains(&"h264") {
        out.push(capability("h264", "software", vec![mode(1920, 1080, 30)]));
    }
    out
}

pub fn create_best_encode_device() -> Result<(ID3D11Device, ID3D11DeviceContext, u64), String> {
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1().map_err(|e| format!("CreateDXGIFactory1: {e}"))? };
    let fl = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut idx = 0u32;
    loop {
        let adapter: IDXGIAdapter1 = match unsafe { factory.EnumAdapters1(idx) } {
            Ok(a) => a,
            Err(_) => break,
        };
        idx += 1;
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        let is_sw = (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0;
        if is_sw || desc.VendorId == 0x1414 {
            continue;
        }
        let mut dev: Option<ID3D11Device> = None;
        let mut ctx: Option<ID3D11DeviceContext> = None;
        if unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&fl),
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )
        }
        .is_ok()
        {
            if let (Some(d), Some(c)) = (dev, ctx) {
                if let Ok(mt) = d.cast::<ID3D11Multithread>() {
                    unsafe {
                        let _ = mt.SetMultithreadProtected(true);
                    }
                }
                let luid = ((desc.AdapterLuid.HighPart as u32 as u64) << 32)
                    | (desc.AdapterLuid.LowPart as u64);
                return Ok((d, c, luid));
            }
        }
    }
    Err("no hardware D3D11 video adapter available".into())
}

#[cfg(test)]
mod tests {
    use super::mf::pack_u64;
    use super::*;

    #[test]
    fn only_modes_not_covered_by_a_larger_one_are_advertised() {
        let list = |modes: Vec<Mode>| -> Vec<(u32, u32, u32)> {
            modes.iter().map(|m| (m.width, m.height, m.fps)).collect()
        };
        assert_eq!(list(cover_modes(|_| true)), [(3840, 2160, 120)]);
        assert_eq!(
            list(cover_modes(|m| m.width * m.height * m.fps <= 3840 * 2160 * 60)),
            [(3840, 2160, 60), (2560, 1440, 120)]
        );
        assert!(cover_modes(|_| false).is_empty());
    }
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

    /// Why the agent keeps encoding a picture that stopped changing: at a moving picture's bitrate
    /// the first frame cannot carry fine detail, and the repeats go on adding it.
    #[test]
    #[ignore = "requires hardware encoders and a D3D11 video device"]
    fn gpu_repeating_a_still_frame_keeps_adding_detail() {
        use crate::capture::CapturedFrame;
        use windows::Win32::System::Com::*;
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap() };
        let (w, h) = (2560u32, 1440u32);
        let mut bgra = vec![255u8; (w * h * 4) as usize];
        let mut seed = 1u32;
        for by in 0..h / 2 {
            for bx in 0..w / 2 {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                if seed & 0x3000_0000 == 0 {
                    for y in by * 2..by * 2 + 2 {
                        for x in bx * 2..bx * 2 + 2 {
                            bgra[((y * w + x) * 4) as usize..][..3].fill(0);
                        }
                    }
                }
            }
        }
        let frame = CapturedFrame { width: w, height: h, texture: None, bgra, row_pitch: w * 4 };
        let params = EncoderParams {
            codec: "hevc",
            profile: "main",
            src_width: w,
            src_height: h,
            width: w,
            height: h,
            fps: 60,
            bitrate: 14_000_000,
            keyframe_seconds: 0.0,
        };
        let (backend, mut enc) = open(&params, None).unwrap();
        let sizes: Vec<usize> = (0..241)
            .map(|i| {
                let packet = enc.encode_frame(&frame, i * 16_666, i == 0, i == 0).unwrap();
                packet.map_or(0, |p| p.data.len())
            })
            .collect();
        let per_half_second: Vec<usize> = sizes[1..].chunks(30).map(|c| c.iter().sum()).collect();
        eprintln!("{backend} sizes: first {} then per 30 repeats {per_half_second:?}", sizes[0]);
        assert!(per_half_second[0] > sizes[0] / 2, "repeats added nothing");
    }

    #[test]
    #[ignore = "requires hardware encoders and a D3D11 video device"]
    fn gpu_4k_desktop_texture_roundtrips_all_four_corners() {
        use crate::capture::{CapturedFrame, DesktopTexture};
        use windows::Win32::Media::MediaFoundation::*;
        use windows::Win32::System::Com::*;
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
            MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
        }
        struct Shutdown;
        impl Drop for Shutdown {
            fn drop(&mut self) {
                unsafe {
                    MFShutdown().unwrap();
                    CoUninitialize();
                }
            }
        }
        let _shutdown = Shutdown;
        let (device, context, luid) = create_best_encode_device().unwrap();
        let (src_w, src_h) = (3840, 2160);
        let row_pitch = src_w as usize * 4;
        let mut bgra = vec![0u8; row_pitch * (src_h as usize)];
        for y in 0..(src_h as usize) {
            let bottom = y >= (src_h as usize) / 2;
            let row = &mut bgra[y * row_pitch..(y + 1) * row_pitch];
            for x in 0..(src_w as usize) {
                let right = x >= (src_w as usize) / 2;
                let (b, g, r) = match (bottom, right) {
                    (false, false) => (0u8, 0u8, 0u8),
                    (false, true) => (0u8, 255u8, 0u8),
                    (true, false) => (255u8, 0u8, 0u8),
                    (true, true) => (255u8, 255u8, 255u8),
                };
                let p = x * 4;
                row[p] = b;
                row[p + 1] = g;
                row[p + 2] = r;
                row[p + 3] = 255;
            }
        }

        let bgra_desc = D3D11_TEXTURE2D_DESC {
            Width: src_w,
            Height: src_h,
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
        let mut bgra_tex = None;
        unsafe { device.CreateTexture2D(&bgra_desc, None, Some(&mut bgra_tex)) }.expect("BGRA tex");
        let bgra_tex = bgra_tex.unwrap();

        unsafe {
            context.UpdateSubresource(
                &bgra_tex,
                0,
                None,
                bgra.as_ptr().cast(),
                row_pitch as u32,
                0,
            );
        }
        let desktop = DesktopTexture {
            device,
            context,
            luid,
            texture: bgra_tex,
        };
        // The fallback reuses staging and host memory even when the source
        // texture rotates. Subsequent writes must leave the retired slot intact.
        let mut cache = crate::capture::Readback::default();
        let first_ptr = cache.read(&desktop).unwrap().0.as_ptr();
        let staging = cache.staging();
        let rotated = desktop.independent_copy().unwrap();
        assert_ne!(desktop.texture, rotated.texture);
        assert_eq!(cache.read(&rotated).unwrap().0.as_ptr(), first_ptr);
        assert_eq!(cache.staging(), staging);
        bgra[0] = 137;
        unsafe {
            rotated.context.UpdateSubresource(
                &rotated.texture,
                0,
                None,
                bgra.as_ptr().cast(),
                row_pitch as u32,
                0,
            );
        }
        assert_eq!(cache.read(&rotated).unwrap().0[0], 137);
        assert_eq!(cache.read(&desktop).unwrap().0[0], 0);
        let mut smaller = None;
        let small_desc = D3D11_TEXTURE2D_DESC {
            Width: 320,
            Height: 180,
            ..bgra_desc
        };
        unsafe {
            desktop
                .device
                .CreateTexture2D(&small_desc, None, Some(&mut smaller))
                .unwrap();
        }
        let resized = DesktopTexture {
            texture: smaller.unwrap(),
            ..rotated
        };
        cache.read(&resized).unwrap();
        assert_ne!(cache.staging(), staging);
        let frame = CapturedFrame {
            width: src_w,
            height: src_h,
            texture: Some(desktop),
            bgra: vec![],
            row_pitch: 0,
        };
        for codec in probe_hardware_encoders() {
            let modes: Vec<_> = codec.modes.iter().map(|m| (m.width, m.height, m.fps)).collect();
            eprintln!("advertised {} {} {modes:?}", codec.codec, codec.acceleration);
        }
        for backend in HARDWARE {
            let params = EncoderParams {
                codec: "h264",
                profile: "main",
                src_width: src_w,
                src_height: src_h,
                width: 1920,
                height: 1080,
                fps: 30,
                bitrate: 6000000,
                keyframe_seconds: 2.0,
            };
            let mut encoder = (backend.open)(&params, frame.texture.as_ref()).unwrap();
            let mut next = |pts: u64, key: bool| {
                (0..10)
                    .find_map(|i| encoder.encode_frame(&frame, pts + i, key, true).unwrap())
                    .expect("missing picture")
            };
            let packet = next(0, true);
            assert!(packet.keyframe);
            assert!(!next(33_333, false).keyframe);
            assert!(next(66_666, true).keyframe, "forced key frame");
            encoder.set_bitrate(3_000_000);
            assert!(
                (0..10).any(|i| encoder
                    .encode_frame(&frame, 100_000 + i, false, false)
                    .unwrap()
                    .is_some()),
                "no picture after a bitrate change"
            );
            eprintln!(
                "backend {}: key frame {} bytes",
                backend.name,
                packet.data.len()
            );
            decode_h264_corners(&packet);

            let mut hevc = EncoderParams {
                codec: "hevc",
                ..params
            };
            hevc.width = 1280;
            hevc.height = 720;
            let mut encoder = (backend.open)(&hevc, frame.texture.as_ref()).unwrap();
            let packet = (0..10)
                .find_map(|i| encoder.encode_frame(&frame, i, true, true).unwrap())
                .expect("missing HEVC picture");
            // Annex B stream carrying the VPS (NAL type 32), possibly after a delimiter.
            assert!(packet.keyframe);
            assert_eq!(packet.data[..4], [0, 0, 0, 1]);
            assert!(packet
                .data
                .windows(4)
                .any(|w| w[..3] == [0, 0, 1] && w[3] >> 1 == 32));
        }
    }

    fn decode_h264_corners(packet: &EncodedPacket) {
        use windows::Win32::Media::MediaFoundation::*;
        use windows::Win32::System::Com::*;
        unsafe {
            let decoder: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER).unwrap();
            let input = MFCreateMediaType().unwrap();
            input
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .unwrap();
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).unwrap();
            input
                .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(1920, 1080))
                .unwrap();
            input.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(30, 1)).unwrap();
            decoder.SetInputType(0, &input, 0).unwrap();
            let configure = || {
                let output = (0..16)
                    .filter_map(|i| decoder.GetOutputAvailableType(0, i).ok())
                    .find(|mt| mt.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12))
                    .expect("NV12");
                decoder.SetOutputType(0, &output, 0).unwrap();
                output.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(1920) as usize
            };
            let mut stride = configure();
            let sample = MFCreateSample().unwrap();
            let buf = MFCreateMemoryBuffer(packet.data.len() as u32).unwrap();
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None).unwrap();
            std::ptr::copy_nonoverlapping(packet.data.as_ptr(), ptr, packet.data.len());
            buf.Unlock().unwrap();
            buf.SetCurrentLength(packet.data.len() as u32).unwrap();
            sample.AddBuffer(&buf).unwrap();
            sample.SetSampleTime(0).unwrap();
            sample.SetSampleDuration(333333).unwrap();
            decoder
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .unwrap();
            decoder
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .unwrap();
            decoder.ProcessInput(0, &sample, 0).unwrap();
            decoder
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)
                .unwrap();
            decoder
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                .unwrap();
            for _ in 0..3 {
                let info = decoder.GetOutputStreamInfo(0).unwrap();
                let result = MFCreateSample().unwrap();
                result
                    .AddBuffer(&MFCreateMemoryBuffer(info.cbSize).unwrap())
                    .unwrap();
                let mut out = [MFT_OUTPUT_DATA_BUFFER::default()];
                out[0].pSample = std::mem::ManuallyDrop::new(Some(result));
                let status = decoder.ProcessOutput(0, &mut out, &mut 0);
                let result = std::mem::ManuallyDrop::take(&mut out[0].pSample);
                let _events = std::mem::ManuallyDrop::take(&mut out[0].pEvents);
                if matches!(&status,Err(e) if e.code()==MF_E_TRANSFORM_STREAM_CHANGE) {
                    stride = configure();
                    continue;
                }
                status.unwrap();
                let buffer = result.unwrap().ConvertToContiguousBuffer().unwrap();
                let mut len = 0;
                buffer.Lock(&mut ptr, None, Some(&mut len)).unwrap();
                let pixels = std::slice::from_raw_parts(ptr, len as usize);
                let corners = [
                    pixels[20 * stride + 20],
                    pixels[20 * stride + 1900],
                    pixels[1060 * stride + 20],
                    pixels[1060 * stride + 1900],
                ];
                buffer.Unlock().unwrap();
                eprintln!("decoded H.264 corner luma: {corners:?}");
                let [tl, tr, bl, br] = corners;
                assert!(
                    tl <= 24 && (140..=190).contains(&tr) && (20..=55).contains(&bl) && br >= 225
                );
                return;
            }
            panic!("no decoded frame");
        }
    }
}
