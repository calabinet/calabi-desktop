//! NVIDIA NVENC backend: the driver's own encode API (`nvEncodeAPI64.dll`, ships with
//! the display driver), without going through Media Foundation. It also works in the
//! service-spawned SYSTEM agent, where the NVIDIA MFT fails to activate.
//!
//! API 11.1. Each NVENC struct is held as a zeroed block of its full size and only the
//! fields used here are written, at offsets measured with `offsetof` against
//! `nvEncodeAPI.h` 11.1 (FFmpeg nv-codec-headers n11.1.5.3, MIT). The encoder
//! configuration comes from the driver's preset and is returned to it with those
//! fields changed. Frames are encoded synchronously, one in flight.

use std::ffi::c_void;
use std::sync::OnceLock;

use windows::core::{s, w, Interface, GUID};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

use super::convert::Nv12Converter;
use super::{create_best_encode_device, Backend, EncodedPacket, EncoderParams, VideoEncoder};
use crate::capture::{CapturedFrame, DesktopTexture};
use crate::worker::Failure;

pub const BACKEND: Backend = Backend {
    name: "nvenc",
    codecs,
    open: |p, desktop| Ok(Box::new(NvencEncoder::new(p, desktop)?)),
};

const API_VERSION: u32 = 11 | (1 << 24);
const fn version(revision: u32) -> u32 {
    API_VERSION | (revision << 16) | (0x7 << 28)
}
/// Some structs additionally set the top bit.
const fn extended(revision: u32) -> u32 {
    version(revision) | (1 << 31)
}

const CODEC_H264: GUID = GUID::from_u128(0x6bc82762_4e63_4ca4_aa85_1e50f321f6bf);
const CODEC_HEVC: GUID = GUID::from_u128(0x790cdc88_4522_4d7b_9425_bda9975f7603);
const PRESET_P3: GUID = GUID::from_u128(0x36850110_3a07_441f_94d5_3670631f91f6);
const PROFILE_H264_MAIN: GUID = GUID::from_u128(0x60b5c1d4_67fe_4790_94d5_c4726d7b6e6d);
const PROFILE_H264_HIGH: GUID = GUID::from_u128(0xe7cbc309_4f7a_4b89_af2a_d537c92be310);
const PROFILE_HEVC_MAIN: GUID = GUID::from_u128(0xb514c39a_b55b_40fa_878f_f1253b4dfdec);

const TUNING_ULTRA_LOW_LATENCY: u32 = 3;
const RC_CBR: u32 = 2;
const BUFFER_FORMAT_NV12: u32 = 1;
const PIC_STRUCT_FRAME: u32 = 1;
const PIC_FLAG_FORCE_IDR: u32 = 0x2;
const PIC_FLAG_OUTPUT_SPSPPS: u32 = 0x4;
const PIC_TYPE_IDR: u32 = 3;
const ERR_NEED_MORE_INPUT: u32 = 17;
const DEVICE_TYPE_DIRECTX: u32 = 0;
const RESOURCE_TYPE_DIRECTX: u32 = 0;
/// Rate-control buffer in frame intervals. One frame gives the least delay but leaves
/// key frames of a still desktop visibly soft.
const VBV_FRAMES: u32 = 5;

/// A zeroed NVENC struct of `WORDS * 8` bytes, written by field offset.
#[repr(C, align(8))]
struct Blob<const WORDS: usize>([u64; WORDS]);

impl<const WORDS: usize> Blob<WORDS> {
    fn new(struct_version: u32) -> Box<Self> {
        let mut blob = Box::new(Self([0; WORDS]));
        blob.set(0, struct_version);
        blob
    }
    fn set<T: Copy>(&mut self, offset: usize, value: T) {
        assert!(offset + std::mem::size_of::<T>() <= WORDS * 8);
        unsafe {
            std::ptr::write_unaligned(self.0.as_mut_ptr().cast::<u8>().add(offset).cast(), value)
        }
    }
    fn get<T: Copy>(&self, offset: usize) -> T {
        assert!(offset + std::mem::size_of::<T>() <= WORDS * 8);
        unsafe { std::ptr::read_unaligned(self.0.as_ptr().cast::<u8>().add(offset).cast()) }
    }
    fn ptr(&mut self) -> *mut c_void {
        self.0.as_mut_ptr().cast()
    }
}

// NV_ENC_CONFIG
type Config = Blob<448>;
const CFG_PROFILE: usize = 4;
const CFG_GOP: usize = 20;
const CFG_FRAME_INTERVAL_P: usize = 24;
const RC: usize = 40; // NV_ENC_CONFIG.rcParams
const RC_MODE: usize = RC + 4;
const RC_AVERAGE: usize = RC + 20;
const RC_MAX: usize = RC + 24;
const RC_VBV_SIZE: usize = RC + 28;
const RC_VBV_DELAY: usize = RC + 32;
const CODEC: usize = 168; // NV_ENC_CONFIG.encodeCodecConfig
const H264_IDR_PERIOD: usize = CODEC + 8;
const H264_VUI: usize = CODEC + 72;
const H264_REPEAT_HEADERS: (usize, u32) = (CODEC, 0x1000);
const HEVC_IDR_PERIOD: usize = CODEC + 20;
const HEVC_VUI: usize = CODEC + 64;
const HEVC_REPEAT_HEADERS: (usize, u32) = (CODEC + 16, 0x80);

// NV_ENC_PRESET_CONFIG
type PresetConfig = Blob<641>;
const PRESET_CFG: usize = 8;

// NV_ENC_INITIALIZE_PARAMS
type InitParams = Blob<226>;
const INIT_CODEC: usize = 4;
const INIT_PRESET: usize = 20;
const INIT_WIDTH: usize = 36;
const INIT_HEIGHT: usize = 40;
const INIT_DAR_WIDTH: usize = 44;
const INIT_DAR_HEIGHT: usize = 48;
const INIT_FPS_NUM: usize = 52;
const INIT_FPS_DEN: usize = 56;
const INIT_ENABLE_PTD: usize = 64;
const INIT_CONFIG: usize = 88;
const INIT_MAX_WIDTH: usize = 96;
const INIT_MAX_HEIGHT: usize = 100;
const INIT_TUNING: usize = 136;

// NV_ENC_RECONFIGURE_PARAMS
type ReconfigureParams = Blob<228>;
const RECONFIGURE_INIT: usize = 8;

// NV_ENC_REGISTER_RESOURCE
type RegisterResource = Blob<192>;
const REG_TYPE: usize = 4;
const REG_WIDTH: usize = 8;
const REG_HEIGHT: usize = 12;
const REG_RESOURCE: usize = 24;
const REG_HANDLE: usize = 32;
const REG_FORMAT: usize = 40;

// NV_ENC_MAP_INPUT_RESOURCE
type MapResource = Blob<193>;
const MAP_REGISTERED: usize = 16;
const MAP_MAPPED: usize = 24;

// NV_ENC_CREATE_BITSTREAM_BUFFER
type CreateBitstream = Blob<97>;
const BITSTREAM_HANDLE: usize = 16;

// NV_ENC_PIC_PARAMS
type PicParams = Blob<418>;
const PIC_WIDTH: usize = 4;
const PIC_HEIGHT: usize = 8;
const PIC_FLAGS: usize = 16;
const PIC_FRAME_INDEX: usize = 20;
const PIC_TIMESTAMP: usize = 24;
const PIC_DURATION: usize = 32;
const PIC_INPUT: usize = 40;
const PIC_OUTPUT: usize = 48;
const PIC_FORMAT: usize = 64;
const PIC_STRUCT: usize = 68;

// NV_ENC_LOCK_BITSTREAM
type LockBitstream = Blob<193>;
const LOCK_OUTPUT: usize = 8;
const LOCK_SIZE: usize = 36;
const LOCK_TIMESTAMP: usize = 40;
const LOCK_DATA: usize = 56;
const LOCK_PICTURE_TYPE: usize = 64;

// NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS
type OpenParams = Blob<194>;
const OPEN_DEVICE_TYPE: usize = 4;
const OPEN_DEVICE: usize = 8;
const OPEN_API_VERSION: usize = 24;

type Status = u32;
/// Every call taking the session and one pointer.
type Call = unsafe extern "system" fn(*mut c_void, *mut c_void) -> Status;

/// The entry points used, in the order of `NV_ENCODE_API_FUNCTION_LIST`.
#[derive(Clone, Copy)]
struct Api {
    count_codecs: unsafe extern "system" fn(*mut c_void, *mut u32) -> Status,
    list_codecs: unsafe extern "system" fn(*mut c_void, *mut GUID, u32, *mut u32) -> Status,
    initialize: Call,
    create_bitstream: Call,
    destroy_bitstream: Call,
    encode: Call,
    lock: Call,
    unlock: Call,
    map: Call,
    unmap: Call,
    destroy: unsafe extern "system" fn(*mut c_void) -> Status,
    open: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Status,
    register: Call,
    unregister: Call,
    reconfigure: Call,
    preset_config: unsafe extern "system" fn(*mut c_void, GUID, GUID, u32, *mut c_void) -> Status,
}

fn check(step: &str, status: Status) -> Result<(), String> {
    if status == 0 {
        Ok(())
    } else {
        Err(format!("{step}: status {status}"))
    }
}

/// The library stays loaded for the life of the process.
fn api() -> Result<&'static Api, String> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(load).as_ref().map_err(Clone::clone)
}

fn load() -> Result<Api, String> {
    unsafe {
        let library = LoadLibraryExW(w!("nvEncodeAPI64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            .map_err(|e| format!("load nvEncodeAPI64.dll: {e}"))?;
        type CreateInstance = unsafe extern "system" fn(*mut c_void) -> Status;
        let create: CreateInstance = std::mem::transmute(
            GetProcAddress(library, s!("NvEncodeAPICreateInstance"))
                .ok_or("NvEncodeAPICreateInstance is missing")?,
        );
        let mut list = Blob::<512>::new(version(2));
        check("create instance", create(list.ptr()))?;
        // Entry points follow the two u32 version and reserved fields.
        let entry = |index: usize| -> Result<usize, String> {
            match list.0[1 + index] {
                0 => Err(format!("function {index} is missing")),
                address => Ok(address as usize),
            }
        };
        macro_rules! function {
            ($index:expr) => {
                std::mem::transmute(entry($index)?)
            };
        }
        Ok(Api {
            count_codecs: function!(1),
            list_codecs: function!(4),
            initialize: function!(11),
            create_bitstream: function!(14),
            destroy_bitstream: function!(15),
            encode: function!(16),
            lock: function!(17),
            unlock: function!(18),
            map: function!(25),
            unmap: function!(26),
            destroy: function!(27),
            open: function!(29),
            register: function!(30),
            unregister: function!(31),
            reconfigure: function!(32),
            preset_config: function!(39),
        })
    }
}

/// An open encode session, destroyed on drop.
struct Session {
    api: &'static Api,
    handle: *mut c_void,
}

impl Session {
    fn open(device: &ID3D11Device) -> Result<Self, String> {
        let api = api()?;
        let mut params = OpenParams::new(version(1));
        params.set(OPEN_DEVICE_TYPE, DEVICE_TYPE_DIRECTX);
        params.set(OPEN_DEVICE, device.as_raw());
        params.set(OPEN_API_VERSION, API_VERSION);
        let mut handle = std::ptr::null_mut();
        let status = unsafe { (api.open)(params.ptr(), &mut handle) };
        // A failed open can still hand out a session that has to be destroyed.
        let session = Self { api, handle };
        check("open session", status)?;
        Ok(session)
    }

    fn call(&self, step: &str, function: Call, argument: *mut c_void) -> Result<(), String> {
        check(step, unsafe { function(self.handle, argument) })
    }

    fn codecs(&self) -> Result<Vec<&'static str>, String> {
        // Ask for the count first: without it the driver returns an empty list.
        let (mut wanted, mut count) = (0u32, 0u32);
        let mut found = [GUID::zeroed(); 16];
        unsafe {
            check(
                "count codecs",
                (self.api.count_codecs)(self.handle, &mut wanted),
            )?;
            check(
                "list codecs",
                (self.api.list_codecs)(
                    self.handle,
                    found.as_mut_ptr(),
                    found.len() as u32,
                    &mut count,
                ),
            )?;
        }
        let found = &found[..(count as usize).min(found.len())];
        Ok([("hevc", CODEC_HEVC), ("h264", CODEC_H264)]
            .into_iter()
            .filter(|(_, g)| found.contains(g))
            .map(|(name, _)| name)
            .collect())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                (self.api.destroy)(self.handle);
            }
        }
    }
}

fn codecs() -> Vec<&'static str> {
    create_best_encode_device()
        .and_then(|(device, _, _)| Session::open(&device)?.codecs())
        .unwrap_or_default()
}

fn set_rate(config: &mut Config, bitrate: u32, fps: u32) {
    let buffer = (bitrate / fps.max(1)).saturating_mul(VBV_FRAMES);
    config.set(RC_MODE, RC_CBR);
    config.set(RC_AVERAGE, bitrate);
    config.set(RC_MAX, bitrate);
    config.set(RC_VBV_SIZE, buffer);
    config.set(RC_VBV_DELAY, buffer);
}

/// Low latency, no B frames, parameter sets with every IDR, BT.709 studio range.
fn configure(config: &mut Config, p: &EncoderParams) -> Result<(), String> {
    let gop = ((p.fps as f64) * p.keyframe_seconds.clamp(1.0, 30.0)).round() as u32;
    let (profile, idr_period, vui, repeat) = match (p.codec, p.profile) {
        ("h264", "high") => (
            PROFILE_H264_HIGH,
            H264_IDR_PERIOD,
            H264_VUI,
            H264_REPEAT_HEADERS,
        ),
        ("h264", _) => (
            PROFILE_H264_MAIN,
            H264_IDR_PERIOD,
            H264_VUI,
            H264_REPEAT_HEADERS,
        ),
        ("hevc", _) => (
            PROFILE_HEVC_MAIN,
            HEVC_IDR_PERIOD,
            HEVC_VUI,
            HEVC_REPEAT_HEADERS,
        ),
        (other, _) => return Err(format!("unsupported codec {other:?}")),
    };
    config.set(0, extended(7));
    config.set(CFG_PROFILE, profile);
    config.set(CFG_GOP, gop);
    config.set(CFG_FRAME_INTERVAL_P, 1u32);
    set_rate(config, p.bitrate, p.fps);
    config.set(idr_period, gop);
    config.set(repeat.0, config.get::<u32>(repeat.0) | repeat.1);
    // VUI: signal type present, unspecified format, limited range, colour description
    // present, then BT.709 primaries, transfer and matrix.
    for (index, value) in [1u32, 5, 0, 1, 1, 1, 1].into_iter().enumerate() {
        config.set(vui + 8 + index * 4, value);
    }
    Ok(())
}

struct Registered {
    texture: *mut c_void,
    handle: *mut c_void,
}

struct NvencEncoder {
    converter: Nv12Converter,
    session: Session,
    init: Box<InitParams>,
    /// Pointed to by `init`.
    config: Box<Config>,
    output: *mut c_void,
    registered: Vec<Registered>,
    width: u32,
    height: u32,
    fps: u32,
    frame_index: u32,
}

impl NvencEncoder {
    fn new(p: &EncoderParams, desktop: Option<&DesktopTexture>) -> Result<Self, String> {
        let codec = match p.codec {
            "h264" => CODEC_H264,
            "hevc" => CODEC_HEVC,
            other => return Err(format!("unsupported codec {other:?}")),
        };
        // Prefer the capture device: the desktop texture is then used in place. It
        // only opens a session if it is an NVIDIA adapter.
        let local = desktop.and_then(|d| {
            let session = Session::open(&d.device).ok()?;
            let texture = Some(d.texture.clone());
            Some((session, d.device.clone(), d.context.clone(), texture))
        });
        let (session, device, context, source) = match local {
            Some(found) => found,
            None => {
                let (device, context, _) = create_best_encode_device()?;
                (Session::open(&device)?, device, context, None)
            }
        };
        let converter = Nv12Converter::new(
            device,
            context,
            (p.src_width, p.src_height),
            (p.width, p.height),
            p.fps,
            source,
        )?;

        let mut preset = PresetConfig::new(extended(4));
        preset.set(PRESET_CFG, extended(7));
        check("preset config", unsafe {
            (session.api.preset_config)(
                session.handle,
                codec,
                PRESET_P3,
                TUNING_ULTRA_LOW_LATENCY,
                preset.ptr(),
            )
        })?;
        let mut config = Config::new(extended(7));
        unsafe {
            std::ptr::copy_nonoverlapping(
                preset.0.as_ptr().cast::<u8>().add(PRESET_CFG),
                config.0.as_mut_ptr().cast::<u8>(),
                std::mem::size_of::<Config>(),
            );
        }
        configure(&mut config, p)?;

        let mut init = InitParams::new(extended(5));
        init.set(INIT_CODEC, codec);
        init.set(INIT_PRESET, PRESET_P3);
        init.set(INIT_WIDTH, p.width);
        init.set(INIT_HEIGHT, p.height);
        init.set(INIT_DAR_WIDTH, p.width);
        init.set(INIT_DAR_HEIGHT, p.height);
        init.set(INIT_FPS_NUM, p.fps);
        init.set(INIT_FPS_DEN, 1u32);
        init.set(INIT_ENABLE_PTD, 1u32);
        init.set(INIT_CONFIG, config.ptr());
        init.set(INIT_MAX_WIDTH, p.width);
        init.set(INIT_MAX_HEIGHT, p.height);
        init.set(INIT_TUNING, TUNING_ULTRA_LOW_LATENCY);
        session.call("initialize encoder", session.api.initialize, init.ptr())?;

        let mut bitstream = CreateBitstream::new(version(1));
        session.call(
            "create bitstream buffer",
            session.api.create_bitstream,
            bitstream.ptr(),
        )?;

        Ok(Self {
            converter,
            session,
            init,
            config,
            output: bitstream.get(BITSTREAM_HANDLE),
            registered: Vec::new(),
            width: p.width,
            height: p.height,
            fps: p.fps,
            frame_index: 0,
        })
    }

    /// The NVENC handle of one of the converter's textures, registered on first use.
    fn register(
        session: &Session,
        registered: &mut Vec<Registered>,
        texture: &ID3D11Texture2D,
        (width, height): (u32, u32),
    ) -> Result<*mut c_void, String> {
        let raw = texture.as_raw();
        if let Some(found) = registered.iter().find(|r| r.texture == raw) {
            return Ok(found.handle);
        }
        let mut params = RegisterResource::new(version(3));
        params.set(REG_TYPE, RESOURCE_TYPE_DIRECTX);
        params.set(REG_WIDTH, width);
        params.set(REG_HEIGHT, height);
        params.set(REG_RESOURCE, raw);
        params.set(REG_FORMAT, BUFFER_FORMAT_NV12);
        session.call("register texture", session.api.register, params.ptr())?;
        let handle = params.get(REG_HANDLE);
        registered.push(Registered {
            texture: raw,
            handle,
        });
        Ok(handle)
    }

    /// Copies the finished picture out of the bitstream buffer.
    fn take_output(&self) -> Result<EncodedPacket, String> {
        let api = self.session.api;
        let mut lock = LockBitstream::new(version(1));
        lock.set(LOCK_OUTPUT, self.output);
        self.session.call("lock bitstream", api.lock, lock.ptr())?;
        let data = unsafe {
            std::slice::from_raw_parts(
                lock.get::<*const u8>(LOCK_DATA),
                lock.get::<u32>(LOCK_SIZE) as usize,
            )
            .to_vec()
        };
        let packet = EncodedPacket {
            data,
            keyframe: lock.get::<u32>(LOCK_PICTURE_TYPE) == PIC_TYPE_IDR,
            pts_us: lock.get(LOCK_TIMESTAMP),
        };
        self.session
            .call("unlock bitstream", api.unlock, self.output)?;
        Ok(packet)
    }
}

impl VideoEncoder for NvencEncoder {
    fn set_bitrate(&mut self, bitrate: u32) {
        set_rate(&mut self.config, bitrate, self.fps);
        let mut params = ReconfigureParams::new(extended(1));
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.init.0.as_ptr().cast::<u8>(),
                params.0.as_mut_ptr().cast::<u8>().add(RECONFIGURE_INIT),
                std::mem::size_of::<InitParams>(),
            );
        }
        // As with the Media Foundation backend, a refused change keeps the old rate.
        if let Err(e) = self
            .session
            .call("reconfigure", self.session.api.reconfigure, params.ptr())
        {
            crate::log_agent_line(&format!("nvenc: bitrate {bitrate} not applied: {e}"));
        }
    }

    fn encode_frame(
        &mut self,
        frame: &CapturedFrame,
        pts_us: u64,
        force_key: bool,
        _first_output: bool,
    ) -> Result<Option<EncodedPacket>, Failure> {
        let size = (self.width, self.height);
        let texture = self.converter.convert(frame)?;
        let registered = Self::register(&self.session, &mut self.registered, texture, size)?;
        let api = self.session.api;

        let mut map = MapResource::new(version(4));
        map.set(MAP_REGISTERED, registered);
        self.session.call("map texture", api.map, map.ptr())?;
        let mapped: *mut c_void = map.get(MAP_MAPPED);

        let mut picture = PicParams::new(extended(4));
        picture.set(PIC_WIDTH, self.width);
        picture.set(PIC_HEIGHT, self.height);
        picture.set(
            PIC_FLAGS,
            if force_key {
                PIC_FLAG_FORCE_IDR | PIC_FLAG_OUTPUT_SPSPPS
            } else {
                0
            },
        );
        picture.set(PIC_FRAME_INDEX, self.frame_index);
        picture.set(PIC_TIMESTAMP, pts_us);
        picture.set(PIC_DURATION, 1_000_000u64 / u64::from(self.fps.max(1)));
        picture.set(PIC_INPUT, mapped);
        picture.set(PIC_OUTPUT, self.output);
        picture.set(PIC_FORMAT, BUFFER_FORMAT_NV12);
        picture.set(PIC_STRUCT, PIC_STRUCT_FRAME);
        self.frame_index = self.frame_index.wrapping_add(1);

        let status = unsafe { (api.encode)(self.session.handle, picture.ptr()) };
        let packet = match status {
            0 => self.take_output().map(Some),
            ERR_NEED_MORE_INPUT => Ok(None),
            other => Err(format!("encode picture: status {other}")),
        };
        self.session.call("unmap texture", api.unmap, mapped)?;
        Ok(packet?)
    }
}

impl Drop for NvencEncoder {
    fn drop(&mut self) {
        let api = self.session.api;
        for r in self.registered.drain(..) {
            let _ = self.session.call("unregister", api.unregister, r.handle);
        }
        let _ = self.session.call(
            "destroy bitstream buffer",
            api.destroy_bitstream,
            self.output,
        );
    }
}
