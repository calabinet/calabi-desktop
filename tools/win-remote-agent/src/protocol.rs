//! Calabi wire framing ([type u8][len u32 BE][payload]), V2 24-byte video header,
//! and frozen Phase 1 flat snake_case JSON schemas.
//! Byte-for-byte aligned with apps/client/internal/remote/video/ and
//! apps/client/internal/winremote/session/frames.go.

use serde::{Deserialize, Serialize};

// Daemon -> agent frame types
pub const TYPE_CONFIG: u8 = 1;
pub const TYPE_SELECT_DISPLAY: u8 = 2;
pub const TYPE_KEYFRAME: u8 = 3;
pub const TYPE_INPUT: u8 = 5;
pub const TYPE_UNLOCK: u8 = 6;
pub const TYPE_PING: u8 = 7;
pub const TYPE_BYE: u8 = 8;
pub const TYPE_DISPLAY_MODE: u8 = 10;
pub const TYPE_VIRTUAL_DISPLAY: u8 = 11;
pub const TYPE_CLIPBOARD: u8 = 12;
pub const TYPE_AUDIO_ON: u8 = 13;
pub const TYPE_FILE_OFFER: u8 = 14;
pub const TYPE_FILE_DATA: u8 = 15;
pub const TYPE_FILE_CANCEL: u8 = 16;
pub const TYPE_HOST_FILE_READ: u8 = 17;
pub const TYPE_FILES_ON: u8 = 18;
pub const TYPE_SYSTEM_ACTION: u8 = 19;
pub const TYPE_VIDEO_SELECT: u8 = 24;
pub const TYPE_CLIPBOARD_IMAGE: u8 = 25;
pub const TYPE_PRIVACY_CONTROL: u8 = 26;

// Agent -> daemon frame types
pub const TYPE_CAPTURE_HELLO: u8 = 101;
pub const TYPE_DISPLAYS: u8 = 102;
pub const TYPE_VIDEO_V1: u8 = 103;
pub const TYPE_UNLOCK_RESULT: u8 = 104;
pub const TYPE_ERROR: u8 = 105;
pub const TYPE_STATS: u8 = 106;
pub const TYPE_PONG: u8 = 107;
pub const TYPE_CURSOR: u8 = 108;
pub const TYPE_AUDIO: u8 = 109;
pub const TYPE_HOST_CLIPBOARD: u8 = 110;
pub const TYPE_AUDIO_STATE: u8 = 111;
pub const TYPE_FILE_READ: u8 = 112;
pub const TYPE_FILE_STATE: u8 = 113;
pub const TYPE_HOST_FILE_OFFER: u8 = 114;
pub const TYPE_HOST_FILE_DATA: u8 = 115;
pub const TYPE_VIDEO_CONFIG: u8 = 116;
pub const TYPE_VIDEO_V2: u8 = 117;
pub const TYPE_HOST_CLIPBOARD_IMAGE: u8 = 118;
// JSON from capture announces the desktop; an empty helper frame confirms watcher startup.
pub const TYPE_USER_STATE: u8 = 119;

pub const CLIPBOARD_LIMIT: usize = 1 << 20;
pub const CLIPBOARD_IMAGE_LIMIT: usize = 8 << 20;
pub const FILE_CHUNK: usize = 64 << 10;

pub const V1_HEADER_SIZE: usize = 17;
pub const V2_HEADER_SIZE: usize = 24;
pub const FLAG_KEYFRAME: u8 = 0x01;

pub const CODEC_ID_H264: u8 = 1;
pub const CODEC_ID_HEVC: u8 = 2;
#[allow(dead_code)]
pub const CODEC_ID_AV1: u8 = 3;

pub fn codec_id_for_name(name: &str) -> u8 {
    match name {
        "h264" => CODEC_ID_H264,
        "hevc" => CODEC_ID_HEVC,
        "av1" => CODEC_ID_AV1,
        _ => 0,
    }
}

#[derive(Debug, Clone)]
pub struct Frame {
    pub frame_type: u8,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn empty(frame_type: u8) -> Self {
        Self {
            frame_type,
            payload: Vec::new(),
        }
    }

    pub fn json<T: Serialize>(frame_type: u8, v: &T) -> Self {
        let payload = serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec());
        Self {
            frame_type,
            payload,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(5 + self.payload.len());
        out.push(self.frame_type);
        out.extend_from_slice(&(self.payload.len() as u32).to_be_bytes());
        out.extend_from_slice(&self.payload);
        out
    }
}

/// Maximum payload length the host agent accepts from the daemon per frame type.
pub fn daemon_frame_limit(t: u8) -> Option<usize> {
    match t {
        TYPE_CONFIG | TYPE_SELECT_DISPLAY => Some(1024),
        TYPE_KEYFRAME | TYPE_PING | TYPE_BYE => Some(0),
        TYPE_INPUT => Some(4096),
        TYPE_AUDIO_ON | TYPE_FILES_ON | TYPE_SYSTEM_ACTION | TYPE_PRIVACY_CONTROL
        | TYPE_FILE_CANCEL => Some(256),
        TYPE_HOST_FILE_READ => Some(512),
        TYPE_VIDEO_SELECT => Some(2048),
        TYPE_FILE_OFFER => Some(32 << 10),
        TYPE_FILE_DATA => Some(5 + FILE_CHUNK),
        TYPE_CLIPBOARD => Some(CLIPBOARD_LIMIT),
        TYPE_CLIPBOARD_IMAGE => Some(CLIPBOARD_IMAGE_LIMIT),
        _ => Some(64 * 1024), // ignore unknown future control frames gracefully up to 64 KiB
    }
}

pub fn encode_v1_video_frame(
    display_id: u32,
    sequence: u32,
    pts_us: u64,
    keyframe: bool,
    bitstream: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(V1_HEADER_SIZE + bitstream.len());
    out.extend_from_slice(&display_id.to_be_bytes());
    out.extend_from_slice(&sequence.to_be_bytes());
    out.extend_from_slice(&pts_us.to_be_bytes());
    out.push(if keyframe { FLAG_KEYFRAME } else { 0 });
    out.extend_from_slice(bitstream);
    out
}

pub fn encode_v2_video_frame(
    display_id: u32,
    sequence: u32,
    pts_us: u64,
    keyframe: bool,
    codec_id: u8,
    generation: u32,
    bitstream: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(V2_HEADER_SIZE + bitstream.len());
    out.extend_from_slice(&display_id.to_be_bytes());
    out.extend_from_slice(&sequence.to_be_bytes());
    out.extend_from_slice(&pts_us.to_be_bytes());
    out.push(if keyframe { FLAG_KEYFRAME } else { 0 });
    out.push(codec_id);
    out.extend_from_slice(&0u16.to_be_bytes()); // reserved = 0
    out.extend_from_slice(&generation.to_be_bytes());
    out.extend_from_slice(bitstream);
    out
}

pub fn encode_audio_frame(pts_us: u64, access_unit: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + access_unit.len());
    out.extend_from_slice(&pts_us.to_be_bytes());
    out.extend_from_slice(access_unit);
    out
}

// --- JSON Schemas ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodecCapability {
    pub codec: String,
    pub profiles: Vec<String>,
    pub bit_depths: Vec<u32>,
    pub chroma: Vec<String>,
    pub acceleration: String,
    pub low_latency: bool,
    pub modes: Vec<Mode>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CaptureHello {
    pub os: &'static str,
    pub video_protocol: Vec<u32>,
    pub video_encoders: Vec<CodecCapability>,
    pub privacy: String,
    pub privacy_exposed: &'static str,
    pub local_privacy_recovery: bool,
    pub clipboard: bool,
    pub clipboard_image: bool,
    pub audio: bool,
    pub files: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DisplayInfo {
    pub id: u32,
    pub w: u32,
    pub h: u32,
    pub scale: f64,
    pub main: bool,
    pub x: i32,
    pub y: i32,
    #[serde(default)]
    pub rotation: u16,
}

/// With what a physical screen can be set to; left out where that is not possible.
#[derive(Debug, Clone, Serialize)]
pub struct OfferedDisplay {
    #[serde(flatten)]
    pub info: DisplayInfo,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sizes: Vec<(u32, u32)>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub scales: Vec<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DisplaysWirePayload {
    pub active_display_id: u32,
    pub displays: Vec<OfferedDisplay>,
    #[serde(rename = "virtual")]
    pub is_virtual: bool,
    /// The virtual display's refresh rate as read back, and the one asked for; 0 if unknown.
    /// For a physical screen these and the scales are set only where it falls short.
    pub refresh_hz: u32,
    pub requested_hz: u32,
    pub actual_scale: u32,
    pub requested_scale: u32,
    pub status_only: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VideoSelect {
    #[serde(default)]
    pub selection_id: u64,
    pub codec: String,
    pub profile: String,
    pub min_generation: u32,
    pub fps: u32,
    pub bitrate: u32,
    #[serde(default)]
    pub max_edge: u32,
    #[serde(default)]
    pub cap_fps: u32,
    #[serde(default)]
    pub cap_max_edge: u32,
    #[serde(default)]
    pub max_width: u32,
    #[serde(default)]
    pub max_height: u32,
    #[serde(default = "default_kf_sec")]
    pub keyframe_seconds: f64,
    #[allow(dead_code)]
    #[serde(default = "default_true")]
    pub low_latency: bool,
}

fn default_kf_sec() -> f64 {
    10.0
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoConfig {
    pub generation: u32,
    pub codec: String,
    pub codec_id: u8,
    pub profile: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    pub bit_depth: u32,
    pub chroma: String,
    pub low_latency: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ConfigUpdate {
    pub fps: Option<u32>,
    pub bitrate: Option<u32>,
    pub max_edge: Option<u32>,
    pub keyframe_seconds: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PrivacyControl {
    pub on: bool,
    #[serde(default)]
    pub lock_now: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SystemAction {
    pub action: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SelectDisplay {
    #[serde(default)]
    pub request_id: u64,
    pub id: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VirtualDisplayReq {
    #[serde(default)]
    pub off: bool,
    #[serde(default)]
    pub w: u32,
    #[serde(default)]
    pub h: u32,
    #[serde(default)]
    pub scale: u32,
}

/// Sets a physical screen; a size or scale of 0 puts back what it had before the session.
#[derive(Debug, Clone, Deserialize)]
pub struct DisplayModeReq {
    pub id: u32,
    #[serde(default)]
    pub w: u32,
    #[serde(default)]
    pub h: u32,
    #[serde(default)]
    pub scale: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AudioOn {
    pub on: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AudioStatePayload {
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channels: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_muted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatsPayload {
    pub locked: bool,
    pub desktop: String,
    pub privacy: String,
    /// Why parts of the desktop show on the physical screens all the same: "hdr", "restart",
    /// "unsupported", or "" when they do not.
    pub privacy_exposed: &'static str,
    pub fps: f64,
    pub encode_ms: f64,
    pub generation: u32,
    pub codec: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_video_select_and_config_roundtrip() {
        let sel_json =
            include_str!("../../../apps/client/internal/remote/video/testdata/select_hevc.json");
        let sel: VideoSelect =
            serde_json::from_str(sel_json).expect("parse golden select_hevc.json");
        assert_eq!(sel.codec, "hevc");
        assert_eq!(sel.profile, "main");
        assert!(sel.min_generation >= 1);

        let cfg_json = include_str!(
            "../../../apps/client/internal/remote/video/testdata/config_hevc_gen1.json"
        );
        let cfg: VideoConfig =
            serde_json::from_str(cfg_json).expect("parse golden config_hevc_gen1.json");
        assert_eq!(cfg.codec, "hevc");
        assert_eq!(cfg.codec_id, CODEC_ID_HEVC);
        assert_eq!(cfg.generation, 1);
    }

    #[test]
    fn golden_v2_binary_header_matches_go() {
        let bin = include_bytes!(
            "../../../apps/client/internal/remote/video/testdata/video_v2_hevc_gen2_key.bin"
        );
        assert!(bin.len() >= V2_HEADER_SIZE);
        let display_id = u32::from_be_bytes(bin[0..4].try_into().unwrap());
        let sequence = u32::from_be_bytes(bin[4..8].try_into().unwrap());
        let pts_us = u64::from_be_bytes(bin[8..16].try_into().unwrap());
        let keyframe = (bin[16] & FLAG_KEYFRAME) != 0;
        let codec_id = bin[17];
        let generation = u32::from_be_bytes(bin[20..24].try_into().unwrap());
        let payload = &bin[V2_HEADER_SIZE..];

        let reencoded = encode_v2_video_frame(
            display_id, sequence, pts_us, keyframe, codec_id, generation, payload,
        );
        assert_eq!(reencoded.as_slice(), bin.as_slice());
    }
}
