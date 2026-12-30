//! Media Foundation backend: vendor hardware MFTs, and the Microsoft software H.264
//! MFT as the last resort.

use windows::core::{Interface, GUID};
use windows::Win32::Foundation::E_NOTIMPL;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_High, eAVEncH264VProfile_Main,
    eAVEncH265VProfile_Main_420_8, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMFAttributes, IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFMediaType, IMFSample,
    IMFTransform, METransformHaveOutput, METransformNeedInput, MFCreateAttributes,
    MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFSampleExtension_CleanPoint, MFTEnum2, MFTEnumEx,
    MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_ADAPTER_LUID, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MF_EVENT_FLAG_NO_WAIT, MF_E_NO_EVENTS_AVAILABLE,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AVG_BITRATE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;

use super::convert::{bgra_to_nv12_cpu, check_pixels, frame_pixels, Nv12Converter};
use super::{create_best_encode_device, Backend, EncodedPacket, EncoderParams, VideoEncoder};
use crate::capture::DesktopTexture;
use crate::worker::Failure;

pub const HARDWARE: Backend = Backend {
    name: "mf-hardware",
    codecs: hardware_codecs,
    open: |p, desktop| Ok(Box::new(MfVideoEncoder::new(p, desktop, true)?)),
};

pub const SOFTWARE: Backend = Backend {
    name: "mf-software",
    codecs: software_codecs,
    open: |p, desktop| Ok(Box::new(MfVideoEncoder::new(p, desktop, false)?)),
};

fn subtype_of(codec: &str) -> Result<GUID, String> {
    match codec {
        "h264" => Ok(MFVideoFormat_H264),
        "hevc" => Ok(MFVideoFormat_HEVC),
        other => Err(format!("unsupported codec {other:?}")),
    }
}

fn hardware_codecs() -> Vec<&'static str> {
    let Ok((_, _, luid)) = create_best_encode_device() else {
        return Vec::new();
    };
    ["hevc", "h264"]
        .into_iter()
        .filter(|codec| {
            subtype_of(codec).is_ok_and(|g| try_activate_mft(g, true, Some(luid)).is_ok())
        })
        .collect()
}

fn software_codecs() -> Vec<&'static str> {
    match try_activate_mft(MFVideoFormat_H264, false, None) {
        Ok(_) => vec!["h264"],
        Err(_) => Vec::new(),
    }
}

pub fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

/// Select the best hardware DXGI adapter supporting D3D11 video processing (excluding Basic Render 0x1414).
fn try_activate_mft(
    subtype: GUID,
    hardware_only: bool,
    adapter_luid: Option<u64>,
) -> Result<IMFTransform, String> {
    let out_reg = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    unsafe {
        let mut arr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        if hardware_only {
            if let Some(luid) = adapter_luid {
                let mut attrs: Option<IMFAttributes> = None;
                if MFCreateAttributes(&mut attrs, 1).is_ok() {
                    if let Some(ref a) = attrs {
                        let _ = a.SetUINT64(&MFT_ENUM_ADAPTER_LUID, luid);
                        let _ = MFTEnum2(
                            MFT_CATEGORY_VIDEO_ENCODER,
                            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                            None,
                            Some(&out_reg),
                            a,
                            &mut arr,
                            &mut count,
                        );
                    }
                }
            }
            if count == 0 {
                let _ = MFTEnumEx(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                    None,
                    Some(&out_reg),
                    &mut arr,
                    &mut count,
                );
            }
        } else {
            let _ = MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                None,
                Some(&out_reg),
                &mut arr,
                &mut count,
            );
        }

        let mut activated: Option<IMFTransform> = None;
        let mut last_err = String::new();
        if count > 0 && !arr.is_null() {
            let slice = std::slice::from_raw_parts_mut(arr, count as usize);
            for slot in slice.iter_mut() {
                if let Some(act) = slot.take() {
                    if activated.is_none() {
                        match act.ActivateObject::<IMFTransform>() {
                            Ok(t) => activated = Some(t),
                            Err(e) => last_err = format!("ActivateObject: {e}"),
                        }
                    }
                }
            }
            CoTaskMemFree(Some(arr as _));
        }

        match activated {
            Some(t) => Ok(t),
            None => Err(if last_err.is_empty() {
                "no matching MFT found".into()
            } else {
                last_err
            }),
        }
    }
}

struct MfVideoEncoder {
    src_width: u32,
    src_height: u32,
    width: u32,
    height: u32,
    fps: u32,

    gpu: Option<Nv12Converter>,
    cpu_nv12: Vec<u8>,
    readback: crate::capture::Readback,

    mft: IMFTransform,
    codec_api: Option<ICodecAPI>,
    event_gen: Option<IMFMediaEventGenerator>,
    input_credits: u32,
    in_id: u32,
    out_id: u32,
    is_async: bool,
}

impl MfVideoEncoder {
    fn new(
        p: &EncoderParams,
        desktop: Option<&DesktopTexture>,
        hardware: bool,
    ) -> Result<Self, String> {
        let EncoderParams {
            codec,
            profile,
            src_width,
            src_height,
            width,
            height,
            fps,
            bitrate,
            keyframe_seconds,
        } = *p;
        let subtype = subtype_of(codec)?;
        let mut gpu_opt: Option<(Nv12Converter, IMFDXGIDeviceManager)> = None;
        let mft: IMFTransform;

        if hardware {
            // Prefer the capture device: the desktop texture is then used in place.
            let local = desktop.and_then(|d| {
                let mft = try_activate_mft(subtype, true, Some(d.luid)).ok()?;
                Some((
                    d.device.clone(),
                    d.context.clone(),
                    mft,
                    Some(d.texture.clone()),
                ))
            });
            let (device, context, hw_mft, source) = match local {
                Some(found) => found,
                None => {
                    let (device, context, luid) = create_best_encode_device()?;
                    let mft = try_activate_mft(subtype, true, Some(luid))?;
                    (device, context, mft, None)
                }
            };
            let mut reset_token = 0u32;
            let mut dev_mgr: Option<IMFDXGIDeviceManager> = None;
            unsafe {
                MFCreateDXGIDeviceManager(&mut reset_token, &mut dev_mgr)
                    .map_err(|e| format!("MFCreateDXGIDeviceManager: {e}"))?;
            }
            let dev_mgr = dev_mgr.ok_or("no DXGI device manager")?;
            unsafe {
                dev_mgr
                    .ResetDevice(&device, reset_token)
                    .map_err(|e| format!("ResetDevice: {e}"))?;
            }
            let converter = Nv12Converter::new(
                device,
                context,
                (src_width, src_height),
                (width, height),
                fps,
                source,
            )?;
            gpu_opt = Some((converter, dev_mgr));
            mft = hw_mft;
        } else {
            if codec != "h264" {
                return Err(format!("no software encoder for {codec}"));
            }
            mft = try_activate_mft(subtype, false, None)?;
        }

        let is_async = unsafe {
            if let Ok(attrs) = mft.GetAttributes() {
                if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    attrs
                        .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                        .map_err(|e| format!("ASYNC_UNLOCK: {e}"))?;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };

        let gpu = if let Some((g, dev_mgr)) = gpu_opt {
            unsafe {
                let _ = mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, dev_mgr.as_raw() as usize);
            }
            Some(g)
        } else {
            None
        };

        let (in_id, out_id) = unsafe {
            let mut ins = [0u32; 1];
            let mut outs = [0u32; 1];
            match mft.GetStreamIDs(&mut ins, &mut outs) {
                Ok(()) => (ins[0], outs[0]),
                Err(e) if e.code() == E_NOTIMPL => (0, 0),
                Err(e) => return Err(format!("GetStreamIDs: {e}")),
            }
        };

        let gop = ((fps as f64) * keyframe_seconds.clamp(1.0, 30.0)).round() as u32;
        let codec_api = mft.cast::<ICodecAPI>().ok();
        if let Some(ref api) = codec_api {
            unsafe {
                let _ = api.SetValue(
                    &CODECAPI_AVEncCommonRateControlMode,
                    &VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
                );
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bitrate));
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
                let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32));
                let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(gop));
                let _ = api.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &VARIANT::from(33u32));
            }
        }

        let build_out = |with_profile: bool| -> Result<IMFMediaType, String> {
            unsafe {
                let mt = MFCreateMediaType().map_err(|e| format!("{e}"))?;
                mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                    .map_err(|e| format!("{e}"))?;
                mt.SetGUID(&MF_MT_SUBTYPE, &subtype)
                    .map_err(|e| format!("{e}"))?;
                mt.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)
                    .map_err(|e| format!("{e}"))?;
                mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                    .map_err(|e| format!("{e}"))?;
                mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))
                    .map_err(|e| format!("{e}"))?;
                mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))
                    .map_err(|e| format!("{e}"))?;
                mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))
                    .map_err(|e| format!("{e}"))?;
                if with_profile {
                    let prof = if codec == "hevc" {
                        eAVEncH265VProfile_Main_420_8.0 as u32
                    } else if profile == "high" {
                        eAVEncH264VProfile_High.0 as u32
                    } else {
                        eAVEncH264VProfile_Main.0 as u32
                    };
                    mt.SetUINT32(&MF_MT_MPEG2_PROFILE, prof)
                        .map_err(|e| format!("{e}"))?;
                }
                Ok(mt)
            }
        };
        let out_mt = build_out(true)?;
        if unsafe { mft.SetOutputType(out_id, &out_mt, 0) }.is_err() {
            let plain = build_out(false)?;
            unsafe {
                mft.SetOutputType(out_id, &plain, 0)
                    .map_err(|e| format!("SetOutputType: {e}"))?;
            }
        }

        unsafe {
            let in_mt = MFCreateMediaType().map_err(|e| format!("{e}"))?;
            in_mt
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| format!("{e}"))?;
            in_mt
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                .map_err(|e| format!("{e}"))?;
            in_mt
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| format!("{e}"))?;
            in_mt
                .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))
                .map_err(|e| format!("{e}"))?;
            in_mt
                .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))
                .map_err(|e| format!("{e}"))?;
            in_mt
                .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))
                .map_err(|e| format!("{e}"))?;
            mft.SetInputType(in_id, &in_mt, 0)
                .map_err(|e| format!("SetInputType(NV12): {e}"))?;
        }

        if let Some(ref api) = codec_api {
            unsafe {
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bitrate));
            }
        }

        unsafe {
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| format!("BEGIN_STREAMING: {e}"))?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| format!("START_OF_STREAM: {e}"))?;
        }

        let event_gen = if is_async {
            Some(
                mft.cast::<IMFMediaEventGenerator>()
                    .map_err(|e| format!("{e}"))?,
            )
        } else {
            None
        };

        Ok(Self {
            src_width,
            src_height,
            width,
            height,
            fps,
            gpu,
            cpu_nv12: Vec::new(),
            readback: Default::default(),
            mft,
            codec_api,
            event_gen,
            input_credits: 0,
            in_id,
            out_id,
            is_async,
        })
    }

    fn force_keyframe(&self) {
        if let Some(ref api) = self.codec_api {
            unsafe {
                let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32));
            }
        }
    }

    fn pull_output(&self) -> Result<Option<EncodedPacket>, String> {
        let stream_info = unsafe {
            self.mft
                .GetOutputStreamInfo(self.out_id)
                .map_err(|e| format!("GetOutputStreamInfo: {e}"))?
        };
        let provides = (stream_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;
        let prealloc = if provides {
            None
        } else {
            unsafe {
                let s = MFCreateSample().map_err(|e| format!("{e}"))?;
                let b = MFCreateMemoryBuffer(stream_info.cbSize.max(1024 * 1024))
                    .map_err(|e| format!("{e}"))?;
                s.AddBuffer(&b).map_err(|e| format!("{e}"))?;
                Some(s)
            }
        };
        let mut out_bufs = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: self.out_id,
            pSample: std::mem::ManuallyDrop::new(prealloc),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        let res = unsafe { self.mft.ProcessOutput(0, &mut out_bufs, &mut status) };
        let sample_opt = unsafe { std::mem::ManuallyDrop::take(&mut out_bufs[0].pSample) };
        let _ev_opt = unsafe { std::mem::ManuallyDrop::take(&mut out_bufs[0].pEvents) };

        match res {
            Ok(()) => {
                let sample = sample_opt.ok_or("null output sample")?;
                let pts_100ns = unsafe { sample.GetSampleTime().unwrap_or(0) };
                let clean =
                    unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0 };
                let data = unsafe {
                    let contig = sample
                        .ConvertToContiguousBuffer()
                        .map_err(|e| format!("ConvertToContiguousBuffer: {e}"))?;
                    let mut ptr: *mut u8 = std::ptr::null_mut();
                    let mut len = 0u32;
                    contig
                        .Lock(&mut ptr, None, Some(&mut len))
                        .map_err(|e| format!("{e}"))?;
                    let out = std::slice::from_raw_parts(ptr, len as usize).to_vec();
                    contig.Unlock().map_err(|e| format!("{e}"))?;
                    out
                };
                Ok(Some(EncodedPacket {
                    data,
                    keyframe: clean,
                    pts_us: (pts_100ns.max(0) / 10) as u64,
                }))
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                if let Ok(mt) = unsafe { self.mft.GetOutputAvailableType(self.out_id, 0) } {
                    unsafe {
                        let _ = self.mft.SetOutputType(self.out_id, &mt, 0);
                    }
                }
                Ok(None)
            }
            Err(e) => Err(format!("ProcessOutput: {e}")),
        }
    }
}

impl VideoEncoder for MfVideoEncoder {
    fn set_bitrate(&mut self, bitrate: u32) {
        if let Some(ref api) = self.codec_api {
            unsafe {
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bitrate));
            }
        }
    }

    fn encode_frame(
        &mut self,
        frame: &crate::capture::CapturedFrame,
        pts_us: u64,
        force_key: bool,
        first_output: bool,
    ) -> Result<Option<EncodedPacket>, Failure> {
        if force_key {
            self.force_keyframe();
        }
        let dur_100ns = (10_000_000i64) / (self.fps.max(1) as i64);
        let pts_100ns = (pts_us as i64) * 10;

        let sample: IMFSample = if let Some(ref mut g) = self.gpu {
            let texture = g.convert(frame)?;
            unsafe {
                let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)
                    .map_err(|e| format!("MFCreateDXGISurfaceBuffer: {e}"))?;
                let s = MFCreateSample().map_err(|e| format!("MFCreateSample: {e}"))?;
                s.AddBuffer(&buf).map_err(|e| format!("AddBuffer: {e}"))?;
                s.SetSampleTime(pts_100ns).map_err(|e| format!("{e}"))?;
                s.SetSampleDuration(dur_100ns).map_err(|e| format!("{e}"))?;
                s
            }
        } else {
            let (bgra, row_pitch) = frame_pixels(frame, &mut self.readback)?;
            check_pixels(bgra, row_pitch, self.src_width, self.src_height)?;
            bgra_to_nv12_cpu(
                bgra,
                row_pitch as usize,
                self.src_width as usize,
                self.src_height as usize,
                self.width as usize,
                self.height as usize,
                &mut self.cpu_nv12,
            );
            unsafe {
                let b = MFCreateMemoryBuffer(self.cpu_nv12.len() as u32)
                    .map_err(|e| format!("MFCreateMemoryBuffer: {e}"))?;
                let mut ptr: *mut u8 = std::ptr::null_mut();
                b.Lock(&mut ptr, None, None).map_err(|e| format!("{e}"))?;
                std::ptr::copy_nonoverlapping(self.cpu_nv12.as_ptr(), ptr, self.cpu_nv12.len());
                b.Unlock().map_err(|e| format!("{e}"))?;
                b.SetCurrentLength(self.cpu_nv12.len() as u32)
                    .map_err(|e| format!("{e}"))?;
                let s = MFCreateSample().map_err(|e| format!("MFCreateSample: {e}"))?;
                s.AddBuffer(&b).map_err(|e| format!("AddBuffer: {e}"))?;
                s.SetSampleTime(pts_100ns).map_err(|e| format!("{e}"))?;
                s.SetSampleDuration(dur_100ns).map_err(|e| format!("{e}"))?;
                s
            }
        };
        if self.is_async {
            let eg = self
                .event_gen
                .as_ref()
                .ok_or_else(|| "missing IMFMediaEventGenerator".to_owned())?;
            let mut submitted = false;
            let deadline = std::time::Instant::now()
                + if first_output {
                    crate::worker::FIRST_FRAME_TIMEOUT
                } else {
                    crate::worker::FRAME_TIMEOUT
                };
            loop {
                if std::time::Instant::now() >= deadline {
                    return Err(if first_output {
                        Failure::FirstFrameTimeout
                    } else {
                        Failure::EncodeTimeout
                    });
                }
                if !submitted && self.input_credits > 0 {
                    unsafe {
                        self.mft
                            .ProcessInput(self.in_id, &sample, 0)
                            .map_err(|e| format!("ProcessInput: {e}"))?;
                    }
                    self.input_credits -= 1;
                    submitted = true;
                }
                let ev = match unsafe { eg.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                    Ok(ev) => ev,
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                        if submitted && self.input_credits > 0 {
                            return Ok(None);
                        }
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        continue;
                    }
                    Err(e) => return Err(format!("GetEvent: {e}").into()),
                };
                let et = unsafe { ev.GetType().map_err(|e| format!("GetType: {e}"))? };
                if et == METransformNeedInput.0 as u32 {
                    self.input_credits = self.input_credits.saturating_add(1);
                } else if et == METransformHaveOutput.0 as u32 {
                    if let Some(pkt) = self.pull_output()? {
                        return Ok(Some(pkt));
                    }
                }
            }
        } else {
            unsafe {
                self.mft
                    .ProcessInput(self.in_id, &sample, 0)
                    .map_err(|e| format!("ProcessInput: {e}"))?;
            }
            self.pull_output().map_err(Into::into)
        }
    }
}

impl Drop for MfVideoEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
    }
}
