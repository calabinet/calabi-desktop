//! Windows remote audio capture (WASAPI Process Loopback / Endpoint Loopback) and
//! Media Foundation AAC-LC 48kHz stereo 1024-sample raw AU encoder (1).
//!
//! Security & Mute Policy:
//! - Runs inside the Console Session agent with zero user-filesystem access.
//! - `mute.rs` mutes the output devices for the whole session where process loopback
//!   works, which is unaffected by it. Elsewhere `local_muted: false` is reported and
//!   the controller says the sound plays on both computers.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::{implement, GUID, HRESULT, Interface};
use windows::Win32::Foundation::{CloseHandle, E_NOTIMPL, HANDLE};
use windows::Win32::Media::Audio::{
    eConsole, eRender, ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVE_FORMAT_PCM,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFTransform, MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio, MFTEnumEx, MFT_CATEGORY_AUDIO_ENCODER,
    MFT_ENUM_FLAG_ALL, MFT_ENUM_FLAG_SORTANDFILTER, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_MT_USER_DATA,
};
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IAgileObject,
    IAgileObject_Impl, BLOB, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcessId, SetEvent, WaitForSingleObject,
};
use windows::Win32::System::Variant::VT_BLOB;

use crate::pipe::OutboundQueue;
use crate::protocol::{
    encode_audio_frame, AudioStatePayload, Frame, TYPE_AUDIO, TYPE_AUDIO_STATE,
};

const TARGET_SAMPLE_RATE: u32 = 48_000;
const TARGET_CHANNELS: u32 = 2;
const TARGET_AVG_BYTES_PER_SEC: u32 = 16_000; // 128 kbps AAC-LC
const AAC_FRAME_SAMPLES: usize = 1024;
const AAC_FRAME_I16_LEN: usize = AAC_FRAME_SAMPLES * (TARGET_CHANNELS as usize);
const DEFAULT_ASC_48K_STEREO: &str = "1190";
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
const SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);

pub struct AudioWorker {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl AudioWorker {
    pub fn start(
        outgoing: OutboundQueue,
        session_start: Instant,
        synthetic: bool,
        local_muted: bool,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            run_audio_thread(outgoing, session_start, synthetic, local_muted, stop_bg);
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for AudioWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

struct ComGuard;
impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

fn send_audio_failed(outgoing: &OutboundQueue, reason: impl Into<String>) {
    let reason = reason.into();
    crate::log_agent_line(&format!("audio failed: {reason}"));
    let payload = AudioStatePayload {
        state: "failed",
        config: None,
        sample_rate: None,
        channels: None,
        local_muted: None,
        reason: Some(reason),
    };
    let _ = outgoing.send(Frame::json(TYPE_AUDIO_STATE, &payload));
}

fn send_audio_on(outgoing: &OutboundQueue, asc_hex: String, local_muted: bool) {
    let payload = AudioStatePayload {
        state: "on",
        config: Some(asc_hex),
        sample_rate: Some(TARGET_SAMPLE_RATE),
        channels: Some(TARGET_CHANNELS),
        local_muted: Some(local_muted),
        reason: None,
    };
    let _ = outgoing.send(Frame::json(TYPE_AUDIO_STATE, &payload));
}

fn run_audio_thread(
    outgoing: OutboundQueue,
    session_start: Instant,
    synthetic: bool,
    local_muted: bool,
    stop: Arc<AtomicBool>,
) {
    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok().is_ok() };
    let _com = com_ok.then_some(ComGuard);

    let mut enc = match MfAacEncoder::new() {
        Ok(e) => e,
        Err(reason) => {
            send_audio_failed(&outgoing, reason);
            return;
        }
    };

    if synthetic {
        send_audio_on(&outgoing, enc.asc_hex.clone(), false);
        run_synthetic_audio_loop(&outgoing, &mut enc, session_start, &stop);
        return;
    }

    let mut loopback = match open_wasapi_loopback() {
        Ok(cap) => cap,
        Err(reason) => {
            send_audio_failed(&outgoing, reason);
            return;
        }
    };

    send_audio_on(&outgoing, enc.asc_hex.clone(), local_muted);
    crate::log_agent_line(&format!(
        "audio on: {} loopback, local_muted={local_muted}",
        if loopback.process { "process" } else { "endpoint" }
    ));
    // One line telling silence apart from a capture that works.
    let opened = Instant::now();
    let mut heard = false;
    let mut reported_silence = false;

    let mut pcm_queue: Vec<i16> = Vec::with_capacity(AAC_FRAME_I16_LEN * 4);
    let mut resample_frac: f64 = 0.0;
    let mut consecutive_reopen_failures: u32 = 0;

    while !stop.load(Ordering::Acquire) && !outgoing.closed() {
        match loopback.drain_into(&mut pcm_queue, &mut resample_frac) {
            Ok(got_frames) => {
                consecutive_reopen_failures = 0;
                if !heard && pcm_queue.iter().any(|&v| v.unsigned_abs() > 8) {
                    heard = true;
                    crate::log_agent_line("audio: sound captured");
                } else if !heard && !reported_silence && opened.elapsed() >= Duration::from_secs(10) {
                    reported_silence = true;
                    crate::log_agent_line("audio: only silence captured in the first 10 s");
                }
                while pcm_queue.len() >= AAC_FRAME_I16_LEN {
                    let chunk: Vec<i16> = pcm_queue.drain(..AAC_FRAME_I16_LEN).collect();
                    let pts_us = session_start.elapsed().as_micros() as u64;
                    match enc.encode_frame(&chunk, pts_us) {
                        Ok(aus) => {
                            for (au_pts_us, au) in aus {
                                let frame = Frame {
                                    frame_type: TYPE_AUDIO,
                                    payload: encode_audio_frame(au_pts_us, &au),
                                };
                                if outgoing.send(frame).is_err() {
                                    return;
                                }
                            }
                        }
                        Err(reason) => {
                            send_audio_failed(&outgoing, reason);
                            return;
                        }
                    }
                }
                if !got_frames {
                    thread::sleep(Duration::from_millis(5));
                }
            }
            Err(LoopbackError::DeviceLost(detail)) => {
                pcm_queue.clear();
                resample_frac = 0.0;
                enc.flush();
                drop(loopback);
                // Wait briefly before trying to re-open the default/process loopback device.
                let mut reopened = None;
                while !stop.load(Ordering::Acquire) && !outgoing.closed() {
                    thread::sleep(Duration::from_millis(250));
                    if stop.load(Ordering::Acquire) || outgoing.closed() {
                        return;
                    }
                    match open_wasapi_loopback() {
                        Ok(cap) => {
                            reopened = Some(cap);
                            break;
                        }
                        Err(_) => {
                            consecutive_reopen_failures =
                                consecutive_reopen_failures.saturating_add(1);
                            if consecutive_reopen_failures >= 16 {
                                send_audio_failed(
                                    &outgoing,
                                    format!("audio device lost and did not recover: {detail}"),
                                );
                                return;
                            }
                        }
                    }
                }
                match reopened {
                    Some(cap) => loopback = cap,
                    None => return,
                }
            }
            Err(LoopbackError::Fatal(reason)) => {
                send_audio_failed(&outgoing, reason);
                return;
            }
        }
    }
}

fn run_synthetic_audio_loop(
    outgoing: &OutboundQueue,
    enc: &mut MfAacEncoder,
    session_start: Instant,
    stop: &AtomicBool,
) {
    let mut phase: f64 = 0.0;
    let phase_step = 2.0 * std::f64::consts::PI * 440.0 / (TARGET_SAMPLE_RATE as f64);
    let frame_period = Duration::from_micros(21_333);
    let mut next_tick = Instant::now();
    let mut pcm = vec![0i16; AAC_FRAME_I16_LEN];

    while !stop.load(Ordering::Acquire) && !outgoing.closed() {
        let now = Instant::now();
        if now < next_tick {
            let rem = next_tick - now;
            thread::sleep(rem.min(Duration::from_millis(5)));
            continue;
        }
        next_tick += frame_period;
        if next_tick + Duration::from_millis(100) < now {
            next_tick = now + frame_period;
        }

        for i in 0..AAC_FRAME_SAMPLES {
            let v = (phase.sin() * 0.2 * 32767.0) as i16;
            phase += phase_step;
            if phase >= 2.0 * std::f64::consts::PI {
                phase -= 2.0 * std::f64::consts::PI;
            }
            pcm[i * 2] = v;
            pcm[i * 2 + 1] = v;
        }

        let pts_us = session_start.elapsed().as_micros() as u64;
        match enc.encode_frame(&pcm, pts_us) {
            Ok(aus) => {
                for (au_pts_us, au) in aus {
                    if outgoing
                        .send(Frame {
                            frame_type: TYPE_AUDIO,
                            payload: encode_audio_frame(au_pts_us, &au),
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            }
            Err(reason) => {
                send_audio_failed(outgoing, reason);
                return;
            }
        }
    }
}

// --- Media Foundation AAC-LC Encoder ---

struct MfAacEncoder {
    mft: IMFTransform,
    in_id: u32,
    out_id: u32,
    provides_samples: bool,
    out_buf_size: u32,
    asc_hex: String,
    sample_index: i64,
}

impl MfAacEncoder {
    fn new() -> Result<Self, String> {
        let out_reg = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: MFAudioFormat_AAC,
        };
        let mft: IMFTransform = unsafe {
            let mut arr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count: u32 = 0;
            MFTEnumEx(
                MFT_CATEGORY_AUDIO_ENCODER,
                MFT_ENUM_FLAG_ALL | MFT_ENUM_FLAG_SORTANDFILTER,
                None,
                Some(&out_reg),
                &mut arr,
                &mut count,
            )
            .map_err(|e| format!("MFTEnumEx AAC: {e}"))?;
            if count == 0 || arr.is_null() {
                return Err("no AAC audio encoder MFT available".into());
            }
            let slice = std::slice::from_raw_parts_mut(arr, count as usize);
            let act = slice[0].take().ok_or("null AAC IMFActivate")?;
            for slot in slice.iter_mut().skip(1) {
                drop(slot.take());
            }
            CoTaskMemFree(Some(arr as _));
            act.ActivateObject()
                .map_err(|e| format!("ActivateObject AAC MFT: {e}"))?
        };

        let (in_id, out_id) = unsafe {
            let mut ins = [0u32; 1];
            let mut outs = [0u32; 1];
            match mft.GetStreamIDs(&mut ins, &mut outs) {
                Ok(()) => (ins[0], outs[0]),
                Err(e) if e.code() == E_NOTIMPL => (0, 0),
                Err(e) => return Err(format!("AAC GetStreamIDs: {e}")),
            }
        };

        unsafe {
            let in_mt = MFCreateMediaType().map_err(|e| format!("AAC in_mt: {e}"))?;
            in_mt
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(|e| format!("{e}"))?;
            in_mt
                .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
                .map_err(|e| format!("{e}"))?;
            in_mt
                .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .map_err(|e| format!("{e}"))?;
            in_mt
                .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, TARGET_SAMPLE_RATE)
                .map_err(|e| format!("{e}"))?;
            in_mt
                .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, TARGET_CHANNELS)
                .map_err(|e| format!("{e}"))?;
            in_mt
                .SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, TARGET_CHANNELS * 2)
                .map_err(|e| format!("{e}"))?;
            in_mt
                .SetUINT32(
                    &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                    TARGET_SAMPLE_RATE * TARGET_CHANNELS * 2,
                )
                .map_err(|e| format!("{e}"))?;
            mft.SetInputType(in_id, &in_mt, 0)
                .map_err(|e| format!("AAC SetInputType: {e}"))?;
        }

        unsafe {
            let out_mt = MFCreateMediaType().map_err(|e| format!("AAC out_mt: {e}"))?;
            out_mt
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(|e| format!("{e}"))?;
            out_mt
                .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
                .map_err(|e| format!("{e}"))?;
            out_mt
                .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .map_err(|e| format!("{e}"))?;
            out_mt
                .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, TARGET_SAMPLE_RATE)
                .map_err(|e| format!("{e}"))?;
            out_mt
                .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, TARGET_CHANNELS)
                .map_err(|e| format!("{e}"))?;
            out_mt
                .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, TARGET_AVG_BYTES_PER_SEC)
                .map_err(|e| format!("{e}"))?;
            out_mt
                .SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)
                .map_err(|e| format!("{e}"))?;
            out_mt
                .SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)
                .map_err(|e| format!("{e}"))?;
            mft.SetOutputType(out_id, &out_mt, 0)
                .map_err(|e| format!("AAC SetOutputType: {e}"))?;
        }

        let asc_hex = unsafe {
            let mut extracted = None;
            if let Ok(cur_out) = mft.GetOutputCurrentType(out_id) {
                if let Ok(sz) = cur_out.GetBlobSize(&MF_MT_USER_DATA) {
                    let mut blob = vec![0u8; sz as usize];
                    if cur_out.GetBlob(&MF_MT_USER_DATA, &mut blob, None).is_ok() && blob.len() > 12
                    {
                        let hex: String = blob[12..].iter().map(|b| format!("{b:02x}")).collect();
                        if !hex.is_empty() {
                            extracted = Some(hex);
                        }
                    }
                }
            }
            extracted.unwrap_or_else(|| DEFAULT_ASC_48K_STEREO.to_string())
        };

        unsafe {
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| format!("AAC BEGIN_STREAMING: {e}"))?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| format!("AAC START_OF_STREAM: {e}"))?;
        }

        let stream_info = unsafe {
            mft.GetOutputStreamInfo(out_id)
                .map_err(|e| format!("AAC GetOutputStreamInfo: {e}"))?
        };
        let provides_samples =
            (stream_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;
        let out_buf_size = stream_info.cbSize.max(4096);

        Ok(Self {
            mft,
            in_id,
            out_id,
            provides_samples,
            out_buf_size,
            asc_hex,
            sample_index: 0,
        })
    }

    fn flush(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }

    fn encode_frame(&mut self, pcm_s16: &[i16], pts_us: u64) -> Result<Vec<(u64, Vec<u8>)>, String> {
        if pcm_s16.len() != AAC_FRAME_I16_LEN {
            return Err("invalid PCM frame size".into());
        }
        let pcm_bytes = pcm_s16.len() * 2;
        let dur_100ns: i64 = (AAC_FRAME_SAMPLES as i64 * 10_000_000) / (TARGET_SAMPLE_RATE as i64);
        let sample = unsafe {
            let b = MFCreateMemoryBuffer(pcm_bytes as u32).map_err(|e| format!("{e}"))?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            b.Lock(&mut ptr, None, None).map_err(|e| format!("{e}"))?;
            std::ptr::copy_nonoverlapping(pcm_s16.as_ptr() as *const u8, ptr, pcm_bytes);
            b.Unlock().map_err(|e| format!("{e}"))?;
            b.SetCurrentLength(pcm_bytes as u32)
                .map_err(|e| format!("{e}"))?;
            let s = MFCreateSample().map_err(|e| format!("{e}"))?;
            s.AddBuffer(&b).map_err(|e| format!("{e}"))?;
            s.SetSampleTime(self.sample_index * dur_100ns)
                .map_err(|e| format!("{e}"))?;
            s.SetSampleDuration(dur_100ns)
                .map_err(|e| format!("{e}"))?;
            s
        };
        self.sample_index += 1;

        unsafe {
            self.mft
                .ProcessInput(self.in_id, &sample, 0)
                .map_err(|e| format!("AAC ProcessInput: {e}"))?;
        }

        let mut out = Vec::new();
        loop {
            let sample_opt = if self.provides_samples {
                None
            } else {
                unsafe {
                    let s = MFCreateSample().map_err(|e| format!("AAC out sample: {e}"))?;
                    let b = MFCreateMemoryBuffer(self.out_buf_size)
                        .map_err(|e| format!("AAC out buf: {e}"))?;
                    s.AddBuffer(&b).map_err(|e| format!("AAC add buf: {e}"))?;
                    Some(s)
                }
            };
            let mut out_bufs = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: self.out_id,
                pSample: std::mem::ManuallyDrop::new(sample_opt),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status: u32 = 0;
            let r = unsafe { self.mft.ProcessOutput(0, &mut out_bufs, &mut status) };
            let s_opt = unsafe { std::mem::ManuallyDrop::take(&mut out_bufs[0].pSample) };
            let _e_opt = unsafe { std::mem::ManuallyDrop::take(&mut out_bufs[0].pEvents) };
            match r {
                Ok(()) => {
                    if let Some(s) = s_opt {
                        let bytes = unsafe {
                            let buf = s
                                .ConvertToContiguousBuffer()
                                .map_err(|e| format!("AAC ConvertToContiguousBuffer: {e}"))?;
                            let mut ptr: *mut u8 = std::ptr::null_mut();
                            let mut cur_len: u32 = 0;
                            buf.Lock(&mut ptr, None, Some(&mut cur_len))
                                .map_err(|e| format!("AAC Lock out buf: {e}"))?;
                            let v = if cur_len > 0 && !ptr.is_null() {
                                std::slice::from_raw_parts(ptr, cur_len as usize).to_vec()
                            } else {
                                Vec::new()
                            };
                            let _ = buf.Unlock();
                            v
                        };
                        if !bytes.is_empty() {
                            out.push((pts_us, bytes));
                        }
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(e) => return Err(format!("AAC ProcessOutput: {e}")),
            }
        }
        Ok(out)
    }
}

impl Drop for MfAacEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
        }
    }
}

// --- WASAPI Process Loopback (Win10 20348+ / Win11) + Default Endpoint Fallback ---

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct ActivationHandler {
    event: HANDLE,
    result: Arc<Mutex<Option<Result<IAudioClient, String>>>>,
}

impl IAgileObject_Impl for ActivationHandler_Impl {}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        activateoperation: windows::core::Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let outcome = (|| -> Result<IAudioClient, String> {
            let op = activateoperation
                .as_ref()
                .ok_or_else(|| "null IActivateAudioInterfaceAsyncOperation".to_string())?;
            let mut hr = HRESULT(0);
            let mut iface = None;
            unsafe {
                op.GetActivateResult(&mut hr, &mut iface)
                    .map_err(|e| format!("GetActivateResult: {e}"))?;
            }
            hr.ok()
                .map_err(|e| format!("ActivateResult HRESULT: {e}"))?;
            let unk = iface.ok_or_else(|| "null activated audio interface".to_string())?;
            unk.cast::<IAudioClient>()
                .map_err(|e| format!("cast IAudioClient: {e}"))
        })();
        if let Ok(mut guard) = self.result.lock() {
            *guard = Some(outcome);
        }
        unsafe {
            let _ = SetEvent(self.event);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
enum SampleFormat {
    Pcm16,
    Pcm32,
    Float32,
}

#[derive(Clone, Copy, Debug)]
struct CaptureFormat {
    sample_rate: u32,
    channels: u16,
    sample_fmt: SampleFormat,
}

enum LoopbackError {
    DeviceLost(String),
    Fatal(String),
}

struct WasapiLoopback {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    format: CaptureFormat,
    process: bool,
}

impl Drop for WasapiLoopback {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

impl WasapiLoopback {
    fn drain_into(
        &self,
        out_s16_48k_stereo: &mut Vec<i16>,
        resample_frac: &mut f64,
    ) -> Result<bool, LoopbackError> {
        let mut got_any = false;
        loop {
            let packet_frames = unsafe {
                match self.capture.GetNextPacketSize() {
                    Ok(n) => n,
                    Err(e)
                        if e.code() == AUDCLNT_E_DEVICE_INVALIDATED
                            || e.code() == AUDCLNT_E_SERVICE_NOT_RUNNING =>
                    {
                        return Err(LoopbackError::DeviceLost(e.to_string()));
                    }
                    Err(e) => return Err(LoopbackError::Fatal(format!("GetNextPacketSize: {e}"))),
                }
            };
            if packet_frames == 0 {
                break;
            }
            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut flags: u32 = 0;
            unsafe {
                match self
                    .capture
                    .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                {
                    Ok(()) => {}
                    Err(e)
                        if e.code() == AUDCLNT_E_DEVICE_INVALIDATED
                            || e.code() == AUDCLNT_E_SERVICE_NOT_RUNNING =>
                    {
                        return Err(LoopbackError::DeviceLost(e.to_string()));
                    }
                    Err(e) => return Err(LoopbackError::Fatal(format!("GetBuffer: {e}"))),
                }
            }
            if num_frames > 0 {
                got_any = true;
                let silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0
                    || data_ptr.is_null();
                if silent {
                    let out_frames = if self.format.sample_rate == TARGET_SAMPLE_RATE {
                        num_frames as usize
                    } else {
                        ((num_frames as f64 * TARGET_SAMPLE_RATE as f64)
                            / (self.format.sample_rate.max(1) as f64))
                            .round() as usize
                    };
                    out_s16_48k_stereo.resize(out_s16_48k_stereo.len() + out_frames * 2, 0);
                } else {
                    let bytes_per_sample = match self.format.sample_fmt {
                        SampleFormat::Pcm16 => 2usize,
                        SampleFormat::Pcm32 | SampleFormat::Float32 => 4usize,
                    };
                    let total_bytes =
                        (num_frames as usize) * (self.format.channels as usize) * bytes_per_sample;
                    let raw = unsafe { std::slice::from_raw_parts(data_ptr, total_bytes) };
                    pcm_convert_to_48k_stereo_s16(
                        raw,
                        self.format,
                        out_s16_48k_stereo,
                        resample_frac,
                    );
                }
            }
            unsafe {
                let _ = self.capture.ReleaseBuffer(num_frames);
            }
        }
        Ok(got_any)
    }
}

fn target_pcm_waveformat() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: TARGET_CHANNELS as u16,
        nSamplesPerSec: TARGET_SAMPLE_RATE,
        nAvgBytesPerSec: TARGET_SAMPLE_RATE * TARGET_CHANNELS * 2,
        nBlockAlign: (TARGET_CHANNELS * 2) as u16,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

fn activate_process_loopback_client() -> Result<IAudioClient, String> {
    unsafe {
        let my_pid = GetCurrentProcessId();
        let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: my_pid,
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };

        let prop = std::mem::ManuallyDrop::new(PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                    vt: VT_BLOB,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: PROPVARIANT_0_0_0 {
                        blob: BLOB {
                            cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                            pBlobData: (&mut params as *mut AUDIOCLIENT_ACTIVATION_PARAMS)
                                as *mut u8,
                        },
                    },
                }),
            },
        });

        let event =
            CreateEventW(None, true, false, None).map_err(|e| format!("CreateEventW: {e}"))?;
        let slot: Arc<Mutex<Option<Result<IAudioClient, String>>>> = Arc::new(Mutex::new(None));
        let handler: IActivateAudioInterfaceCompletionHandler = ActivationHandler {
            event,
            result: Arc::clone(&slot),
        }
        .into();

        let _op = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*prop),
            &handler,
        )
        .map_err(|e| {
            let _ = CloseHandle(event);
            format!("ActivateAudioInterfaceAsync: {e}")
        })?;

        let wait = WaitForSingleObject(event, 4000);
        let _ = CloseHandle(event);
        if wait.0 != 0 {
            return Err(format!("ActivateAudioInterfaceAsync wait failed: {}", wait.0));
        }

        let res = slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or_else(|| "audio activation handler returned no result".to_string())?;
        res
    }
}

fn open_process_loopback() -> Result<WasapiLoopback, String> {
    let client = activate_process_loopback_client()?;
    let wfx = target_pcm_waveformat();
    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    unsafe {
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                1_000_000, // 100 ms buffer
                0,
                &wfx,
                None,
            )
            .map_err(|e| format!("process loopback Initialize: {e}"))?;
        let capture: IAudioCaptureClient = client
            .GetService()
            .map_err(|e| format!("process loopback GetService: {e}"))?;
        client
            .Start()
            .map_err(|e| format!("process loopback Start: {e}"))?;
        Ok(WasapiLoopback {
            client,
            capture,
            format: CaptureFormat {
                sample_rate: TARGET_SAMPLE_RATE,
                channels: TARGET_CHANNELS as u16,
                sample_fmt: SampleFormat::Pcm16,
            },
            process: true,
        })
    }
}

fn describe_mix_format(ptr: *const WAVEFORMATEX) -> Result<CaptureFormat, String> {
    let wf = unsafe { *ptr };
    let tag = wf.wFormatTag;
    let bits = wf.wBitsPerSample;
    let channels = wf.nChannels.max(1);
    let sample_rate = wf.nSamplesPerSec.max(8000);
    let sample_fmt = if tag == WAVE_FORMAT_PCM as u16 {
        match bits {
            16 => SampleFormat::Pcm16,
            32 => SampleFormat::Pcm32,
            other => return Err(format!("unsupported PCM bit depth: {other}")),
        }
    } else if tag == WAVE_FORMAT_IEEE_FLOAT as u16 {
        SampleFormat::Float32
    } else if tag == WAVE_FORMAT_EXTENSIBLE as u16 {
        let ext = unsafe { std::ptr::read_unaligned(ptr as *const WAVEFORMATEXTENSIBLE) };
        let sub = ext.SubFormat;
        if sub == SUBTYPE_IEEE_FLOAT {
            SampleFormat::Float32
        } else if sub == SUBTYPE_PCM {
            match bits {
                16 => SampleFormat::Pcm16,
                32 => SampleFormat::Pcm32,
                other => return Err(format!("unsupported extensible PCM bit depth: {other}")),
            }
        } else {
            return Err("unsupported extensible audio format".into());
        }
    } else {
        return Err(format!("unsupported WAVEFORMATEX tag: {tag}"));
    };
    Ok(CaptureFormat {
        sample_rate,
        channels,
        sample_fmt,
    })
}

fn open_default_endpoint_loopback() -> Result<WasapiLoopback, String> {
    unsafe {
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("CoCreateInstance(MMDeviceEnumerator): {e}"))?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| format!("no active default audio output device: {e}"))?;
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("Activate IAudioClient: {e}"))?;

        let target = target_pcm_waveformat();
        let flags_conv = AUDCLNT_STREAMFLAGS_LOOPBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        let format = if client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags_conv,
                1_000_000,
                0,
                &target,
                None,
            )
            .is_ok()
        {
            CaptureFormat {
                sample_rate: TARGET_SAMPLE_RATE,
                channels: TARGET_CHANNELS as u16,
                sample_fmt: SampleFormat::Pcm16,
            }
        } else {
            let mix_ptr = client
                .GetMixFormat()
                .map_err(|e| format!("GetMixFormat: {e}"))?;
            let fmt = describe_mix_format(mix_ptr);
            let init_res = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                1_000_000,
                0,
                mix_ptr,
                None,
            );
            CoTaskMemFree(Some(mix_ptr as _));
            init_res.map_err(|e| format!("endpoint loopback Initialize: {e}"))?;
            fmt?
        };

        let capture: IAudioCaptureClient = client
            .GetService()
            .map_err(|e| format!("endpoint loopback GetService: {e}"))?;
        client
            .Start()
            .map_err(|e| format!("endpoint loopback Start: {e}"))?;

        Ok(WasapiLoopback {
            client,
            capture,
            format,
            process: false,
        })
    }
}

/// Muting this computer is only safe with process loopback (build 20348+).
pub fn process_loopback_available() -> bool {
    open_process_loopback().is_ok()
}

fn open_wasapi_loopback() -> Result<WasapiLoopback, String> {
    // Process loopback (build 20348+) ignores the device's mute; the endpoint
    // loopback is for older Windows.
    match open_process_loopback() {
        Ok(cap) => Ok(cap),
        Err(proc_err) => open_default_endpoint_loopback()
            .map_err(|ep_err| format!("{ep_err} (process loopback: {proc_err})")),
    }
}

fn pcm_convert_to_48k_stereo_s16(
    raw: &[u8],
    fmt: CaptureFormat,
    out: &mut Vec<i16>,
    resample_frac: &mut f64,
) {
    let ch = fmt.channels.max(1) as usize;
    let bps = match fmt.sample_fmt {
        SampleFormat::Pcm16 => 2usize,
        SampleFormat::Pcm32 | SampleFormat::Float32 => 4usize,
    };
    let frame_bytes = ch * bps;
    if frame_bytes == 0 || raw.len() < frame_bytes {
        return;
    }
    let in_frames = raw.len() / frame_bytes;

    let read_stereo = |frame_idx: usize| -> (f32, f32) {
        let base = frame_idx * frame_bytes;
        let sample = |c: usize| -> f32 {
            let off = base + c * bps;
            match fmt.sample_fmt {
                SampleFormat::Pcm16 => {
                    let v = i16::from_le_bytes([raw[off], raw[off + 1]]);
                    (v as f32) / 32768.0
                }
                SampleFormat::Pcm32 => {
                    let v = i32::from_le_bytes([
                        raw[off],
                        raw[off + 1],
                        raw[off + 2],
                        raw[off + 3],
                    ]);
                    (v as f32) / 2147483648.0
                }
                SampleFormat::Float32 => f32::from_le_bytes([
                    raw[off],
                    raw[off + 1],
                    raw[off + 2],
                    raw[off + 3],
                ]),
            }
        };
        if ch == 1 {
            let m = sample(0);
            (m, m)
        } else {
            (sample(0), sample(1))
        }
    };

    let to_i16 = |v: f32| -> i16 { (v.clamp(-1.0, 1.0) * 32767.0).round() as i16 };

    // Fast path: already 48kHz stereo S16LE.
    if fmt.sample_rate == TARGET_SAMPLE_RATE
        && ch == 2
        && matches!(fmt.sample_fmt, SampleFormat::Pcm16)
    {
        out.reserve(in_frames * 2);
        for chunk in raw[..in_frames * 4].chunks_exact(2) {
            out.push(i16::from_le_bytes([chunk[0], chunk[1]]));
        }
        return;
    }

    if fmt.sample_rate == TARGET_SAMPLE_RATE {
        out.reserve(in_frames * 2);
        for i in 0..in_frames {
            let (l, r) = read_stereo(i);
            out.push(to_i16(l));
            out.push(to_i16(r));
        }
        return;
    }

    // Linear resampling from fmt.sample_rate -> 48000 Hz.
    let step = (fmt.sample_rate as f64) / (TARGET_SAMPLE_RATE as f64);
    let mut pos = *resample_frac;
    while pos < in_frames as f64 {
        let i0 = (pos.floor() as usize).min(in_frames - 1);
        let i1 = (i0 + 1).min(in_frames - 1);
        let frac = (pos - (i0 as f64)) as f32;
        let (l0, r0) = read_stereo(i0);
        let (l1, r1) = read_stereo(i1);
        out.push(to_i16(l0 + (l1 - l0) * frac));
        out.push(to_i16(r0 + (r1 - r0) * frac));
        pos += step;
    }
    *resample_frac = pos - (in_frames as f64);
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_FULL, MF_VERSION};

    /// Lab probe: does loopback still hear audio while the output device is muted?
    /// Run it while another process (not a child of this one) plays a tone.
    #[test]
    #[ignore]
    fn probe_loopback_under_endpoint_mute() {
        use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
        fn peak(cap: &WasapiLoopback) -> i32 {
            let (mut pcm, mut frac) = (Vec::new(), 0.0);
            let _ = cap.drain_into(&mut pcm, &mut frac);
            pcm.clear();
            let until = Instant::now() + Duration::from_millis(1500);
            while Instant::now() < until {
                let _ = cap.drain_into(&mut pcm, &mut frac);
                thread::sleep(Duration::from_millis(5));
            }
            pcm.iter().map(|&v| (v as i32).abs()).max().unwrap_or(-1)
        }
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).unwrap();
            let volume: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None).unwrap();
            let was_muted = volume.GetMute().unwrap();
            for muted in [false, true] {
                volume.SetMute(muted, std::ptr::null()).unwrap();
                thread::sleep(Duration::from_millis(300));
                let process = open_process_loopback().map(|c| peak(&c));
                let endpoint = open_default_endpoint_loopback().map(|c| peak(&c));
                println!("muted={muted} process={process:?} endpoint={endpoint:?}");
            }
            volume.SetMute(was_muted.as_bool(), std::ptr::null()).unwrap();
        }
    }

    #[test]
    fn audio_frame_wire_layout_matches_frontend() {
        let au = [0xde, 0xad, 0xbe, 0xef];
        let wire = encode_audio_frame(0x0102_0304_0506_0708, &au);
        assert_eq!(wire.len(), 12);
        assert_eq!(&wire[..8], &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(&wire[8..], &au);
    }

    #[test]
    fn pcm_convert_handles_float_mono_and_44100_resample() {
        // Mono 44.1kHz f32 -> 48kHz stereo s16
        let mut raw = Vec::new();
        for i in 0..441 {
            let s = ((i as f32) / 441.0).sin() * 0.5;
            raw.extend_from_slice(&s.to_le_bytes());
        }
        let mut out = Vec::new();
        let mut frac = 0.0;
        pcm_convert_to_48k_stereo_s16(
            &raw,
            CaptureFormat {
                sample_rate: 44_100,
                channels: 1,
                sample_fmt: SampleFormat::Float32,
            },
            &mut out,
            &mut frac,
        );
        // 441 frames @ 44.1kHz == 10ms -> ~480 stereo frames (960 i16 samples) @ 48kHz.
        assert!((out.len() as i32 - 960).abs() <= 4, "got {} samples", out.len());
        // Mono duplicated identically to L & R.
        for pair in out.chunks_exact(2) {
            assert_eq!(pair[0], pair[1]);
        }
    }

    #[test]
    fn mf_aac_encoder_emits_raw_access_units_and_asc() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).expect("MFStartup");
        }
        let mut enc = MfAacEncoder::new().expect("MfAacEncoder::new");
        assert!(
            enc.asc_hex.len() >= 4 && enc.asc_hex.len() % 2 == 0,
            "unexpected asc_hex: {}",
            enc.asc_hex
        );
        let mut pcm = vec![0i16; AAC_FRAME_I16_LEN];
        let mut total_aus = 0usize;
        for f in 0..8 {
            for i in 0..AAC_FRAME_SAMPLES {
                let v = (((f * AAC_FRAME_SAMPLES + i) as f64 * 440.0 * 2.0 * std::f64::consts::PI
                    / 48_000.0)
                    .sin()
                    * 8000.0) as i16;
                pcm[i * 2] = v;
                pcm[i * 2 + 1] = v;
            }
            let aus = enc
                .encode_frame(&pcm, (f as u64) * 21_333)
                .expect("encode_frame");
            total_aus += aus.len();
        }
        assert!(total_aus >= 4, "expected AAC AUs, got {total_aus}");
        drop(enc);
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}
