//! Pure platform-independent state machine and input/generation logic for calabi-win-remote-host.
//! Kept free of Win32 side effects so every invariant is directly unit-tested.

use std::collections::BTreeSet;

/// Single-owner video configuration generation counter.
/// Only incremented when an encoder is created or recreated (codec switch, resize, display switch,
/// driver reset). In-place bitrate changes MUST NOT call `allocate_next`.
#[derive(Debug, Default)]
pub struct GenerationTracker {
    current: u32,
}

impl GenerationTracker {
    pub fn allocate_next(&mut self, min_generation: u32) -> u32 {
        let next = self.current.saturating_add(1).max(min_generation).max(1);
        self.current = next;
        next
    }

    pub fn current(&self) -> u32 {
        self.current
    }
}

/// Parsed binary input events from TypeInput (5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    Move {
        display_id: u32,
        x_norm: u16,
        y_norm: u16,
    },
    Button {
        display_id: u32,
        x_norm: u16,
        y_norm: u16,
        button: u8, // 0=left, 1=right, 2=middle, 3=x1, 4=x2
        down: bool,
        clicks: u8,
    },
    Scroll {
        dx: i32,
        dy: i32,
        pixels: bool,
    },
    Text(String),
    KeyHID {
        usage: u16,
        down: bool,
        modifiers: u32,
    },
}

pub fn parse_input_event(p: &[u8]) -> Option<InputEvent> {
    let subtype = *p.first()?;
    match subtype {
        1 if p.len() == 9 => Some(InputEvent::Move {
            display_id: u32::from_be_bytes(p[1..5].try_into().ok()?),
            x_norm: u16::from_be_bytes(p[5..7].try_into().ok()?),
            y_norm: u16::from_be_bytes(p[7..9].try_into().ok()?),
        }),
        2 if p.len() == 12 && p[9] <= 4 && p[10] <= 1 => Some(InputEvent::Button {
            display_id: u32::from_be_bytes(p[1..5].try_into().ok()?),
            x_norm: u16::from_be_bytes(p[5..7].try_into().ok()?),
            y_norm: u16::from_be_bytes(p[7..9].try_into().ok()?),
            button: p[9],
            down: p[10] == 1,
            clicks: p[11],
        }),
        3 if p.len() == 10 => Some(InputEvent::Scroll {
            dx: i32::from_be_bytes(p[1..5].try_into().ok()?),
            dy: i32::from_be_bytes(p[5..9].try_into().ok()?),
            pixels: p[9] != 0,
        }),
        5 if p.len() > 1 && p.len() <= 4096 => {
            let s = std::str::from_utf8(&p[1..]).ok()?;
            Some(InputEvent::Text(s.to_string()))
        }
        6 if p.len() == 8 && p[3] <= 1 => Some(InputEvent::KeyHID {
            usage: u16::from_be_bytes(p[1..3].try_into().ok()?),
            down: p[3] == 1,
            modifiers: u32::from_be_bytes(p[4..8].try_into().ok()?),
        }),
        _ => None,
    }
}

/// Complete USB HID Usage Page 0x07 (Keyboard/Keypad) -> Windows PS/2 Set 1 hardware ScanCode + extended flag.
pub fn hid_usage_to_scancode(usage: u16) -> Option<(u16, bool)> {
    let pair = match usage {
        // Letters A-Z (0x04..=0x1D)
        0x04 => (0x1E, false), // A
        0x05 => (0x30, false), // B
        0x06 => (0x2E, false), // C
        0x07 => (0x20, false), // D
        0x08 => (0x12, false), // E
        0x09 => (0x21, false), // F
        0x0A => (0x22, false), // G
        0x0B => (0x23, false), // H
        0x0C => (0x17, false), // I
        0x0D => (0x24, false), // J
        0x0E => (0x25, false), // K
        0x0F => (0x26, false), // L
        0x10 => (0x32, false), // M
        0x11 => (0x31, false), // N
        0x12 => (0x18, false), // O
        0x13 => (0x19, false), // P
        0x14 => (0x10, false), // Q
        0x15 => (0x13, false), // R
        0x16 => (0x1F, false), // S
        0x17 => (0x14, false), // T
        0x18 => (0x16, false), // U
        0x19 => (0x2F, false), // V
        0x1A => (0x11, false), // W
        0x1B => (0x2D, false), // X
        0x1C => (0x15, false), // Y
        0x1D => (0x2C, false), // Z

        // Digits 1-0 (0x1E..=0x27)
        0x1E => (0x02, false), // 1
        0x1F => (0x03, false), // 2
        0x20 => (0x04, false), // 3
        0x21 => (0x05, false), // 4
        0x22 => (0x06, false), // 5
        0x23 => (0x07, false), // 6
        0x24 => (0x08, false), // 7
        0x25 => (0x09, false), // 8
        0x26 => (0x0A, false), // 9
        0x27 => (0x0B, false), // 0

        // Control & punctuation (0x28..=0x39)
        0x28 => (0x1C, false), // Enter
        0x29 => (0x01, false), // Escape
        0x2A => (0x0E, false), // Backspace
        0x2B => (0x0F, false), // Tab
        0x2C => (0x39, false), // Space
        0x2D => (0x0C, false), // -
        0x2E => (0x0D, false), // =
        0x2F => (0x1A, false), // [
        0x30 => (0x1B, false), // ]
        0x31 => (0x2B, false), // \
        0x32 => (0x2B, false), // Non-US #
        0x33 => (0x27, false), // ;
        0x34 => (0x28, false), // '
        0x35 => (0x29, false), // `
        0x36 => (0x33, false), // ,
        0x37 => (0x34, false), // .
        0x38 => (0x35, false), // /
        0x39 => (0x3A, false), // CapsLock

        // Function keys F1-F12 (0x3A..=0x45)
        0x3A => (0x3B, false),
        0x3B => (0x3C, false),
        0x3C => (0x3D, false),
        0x3D => (0x3E, false),
        0x3E => (0x3F, false),
        0x3F => (0x40, false),
        0x40 => (0x41, false),
        0x41 => (0x42, false),
        0x42 => (0x43, false),
        0x43 => (0x44, false), // F10
        0x44 => (0x57, false), // F11
        0x45 => (0x58, false), // F12

        // System / Navigation cluster (0x46..=0x52)
        0x46 => (0x37, true),  // PrintScreen
        0x47 => (0x46, false), // ScrollLock
        0x49 => (0x52, true),  // Insert
        0x4A => (0x47, true),  // Home
        0x4B => (0x49, true),  // PageUp
        0x4C => (0x53, true),  // Delete
        0x4D => (0x4F, true),  // End
        0x4E => (0x51, true),  // PageDown
        0x4F => (0x4D, true),  // Right Arrow
        0x50 => (0x4B, true),  // Left Arrow
        0x51 => (0x50, true),  // Down Arrow
        0x52 => (0x48, true),  // Up Arrow

        // Numpad (0x53..=0x63)
        0x53 => (0x45, true),  // NumLock
        0x54 => (0x35, true),  // Numpad /
        0x55 => (0x37, false), // Numpad *
        0x56 => (0x4A, false), // Numpad -
        0x57 => (0x4E, false), // Numpad +
        0x58 => (0x1C, true),  // Numpad Enter
        0x59 => (0x4F, false), // Numpad 1
        0x5A => (0x50, false), // Numpad 2
        0x5B => (0x51, false), // Numpad 3
        0x5C => (0x4B, false), // Numpad 4
        0x5D => (0x4C, false), // Numpad 5
        0x5E => (0x4D, false), // Numpad 6
        0x5F => (0x47, false), // Numpad 7
        0x60 => (0x48, false), // Numpad 8
        0x61 => (0x49, false), // Numpad 9
        0x62 => (0x52, false), // Numpad 0
        0x63 => (0x53, false), // Numpad .
        0x64 => (0x56, false), // Non-US \
        0x65 => (0x5D, true),  // ContextMenu / Application

        // F13-F24 (0x68..=0x73)
        0x68 => (0x64, false),
        0x69 => (0x65, false),
        0x6A => (0x66, false),
        0x6B => (0x67, false),
        0x6C => (0x68, false),
        0x6D => (0x69, false),
        0x6E => (0x6A, false),
        0x6F => (0x6B, false),
        0x70 => (0x6C, false),
        0x71 => (0x6D, false),
        0x72 => (0x6E, false),
        0x73 => (0x76, false),

        // Modifiers (0xE0..=0xE7)
        0xE0 => (0x1D, false), // Left Ctrl
        0xE1 => (0x2A, false), // Left Shift
        0xE2 => (0x38, false), // Left Alt
        0xE3 => (0x5B, true),  // Left Win
        0xE4 => (0x1D, true),  // Right Ctrl
        0xE5 => (0x36, false), // Right Shift
        0xE6 => (0x38, true),  // Right Alt
        0xE7 => (0x5C, true),  // Right Win

        _ => return None,
    };
    Some(pair)
}

/// Tracks held hardware keys so desktop switches or disconnects never leave stuck modifiers.
#[derive(Debug, Default)]
pub struct PressedKeys {
    held: BTreeSet<(u16, bool)>,
}

impl PressedKeys {
    pub fn record(&mut self, scancode: u16, extended: bool, down: bool) {
        if down {
            self.held.insert((scancode, extended));
        } else {
            self.held.remove(&(scancode, extended));
        }
    }

    pub fn take_all(&mut self) -> Vec<(u16, bool)> {
        let keys: Vec<(u16, bool)> = self.held.iter().copied().collect();
        self.held.clear();
        keys
    }
}

/// Scale dimensions to fit `max_edge` while keeping both width and height even (>= 64).
pub fn scaled_even_dimensions(w: u32, h: u32, max_edge: u32) -> (u32, u32) {
    let mut ow = w.max(64);
    let mut oh = h.max(64);
    if max_edge >= 64 {
        let long = ow.max(oh);
        if long > max_edge {
            ow = ((ow as u64 * max_edge as u64) / long as u64) as u32;
            oh = ((oh as u64 * max_edge as u64) / long as u64) as u32;
        }
    }
    ow = (ow & !1).max(64);
    oh = (oh & !1).max(64);
    (ow, oh)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorShapeKind {
    Monochrome,
    Color,
    MaskedColor,
}

/// Converts a DXGI pointer shape buffer into unpremultiplied RGBA bytes (w x h x 4).
pub fn convert_dxgi_pointer_to_rgba(
    kind: CursorShapeKind,
    width: u32,
    height: u32,
    pitch: u32,
    data: &[u8],
) -> Option<(u32, u32, Vec<u8>)> {
    if width == 0 || height == 0 || pitch == 0 {
        return None;
    }
    match kind {
        CursorShapeKind::Monochrome => {
            if height < 2 || height % 2 != 0 {
                return None;
            }
            let actual_h = height / 2;
            let row_bytes = pitch as usize;
            let need = row_bytes.checked_mul(height as usize)?;
            if data.len() < need {
                return None;
            }
            let mut rgba = vec![0u8; (width as usize) * (actual_h as usize) * 4];
            for y in 0..actual_h as usize {
                let and_row = &data[y * row_bytes..(y + 1) * row_bytes];
                let xor_row = &data[(y + actual_h as usize) * row_bytes
                    ..(y + actual_h as usize + 1) * row_bytes];
                for x in 0..width as usize {
                    let byte_idx = x / 8;
                    if byte_idx >= row_bytes {
                        break;
                    }
                    let mask = 0x80u8 >> (x % 8);
                    let and_bit = (and_row[byte_idx] & mask) != 0;
                    let xor_bit = (xor_row[byte_idx] & mask) != 0;
                    let dst = (y * width as usize + x) * 4;
                    let px = match (and_bit, xor_bit) {
                        (false, false) => [0, 0, 0, 255],       // opaque black
                        (false, true) => [255, 255, 255, 255],  // opaque white
                        (true, false) => [0, 0, 0, 0],          // transparent
                        (true, true) => [24, 24, 24, 255],      // inverted (e.g. I-beam) -> visible dark
                    };
                    rgba[dst..dst + 4].copy_from_slice(&px);
                }
            }
            Some((width, actual_h, rgba))
        }
        CursorShapeKind::Color | CursorShapeKind::MaskedColor => {
            let row_bytes = pitch as usize;
            let min_row = (width as usize).checked_mul(4)?;
            if row_bytes < min_row {
                return None;
            }
            let need = row_bytes.checked_mul(height as usize)?;
            if data.len() < need {
                return None;
            }
            let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];
            for y in 0..height as usize {
                let src_row = &data[y * row_bytes..y * row_bytes + min_row];
                let dst_row = &mut rgba[y * min_row..(y + 1) * min_row];
                for x in 0..width as usize {
                    let i = x * 4;
                    let (b, g, r, a) = (src_row[i], src_row[i + 1], src_row[i + 2], src_row[i + 3]);
                    if kind == CursorShapeKind::Color {
                        dst_row[i] = r;
                        dst_row[i + 1] = g;
                        dst_row[i + 2] = b;
                        dst_row[i + 3] = a;
                    } else if a == 0 {
                        // MaskedColor: alpha == 0 means opaque RGB pixel.
                        dst_row[i] = r;
                        dst_row[i + 1] = g;
                        dst_row[i + 2] = b;
                        dst_row[i + 3] = 255;
                    } else if r == 0 && g == 0 && b == 0 {
                        dst_row[i..i + 4].copy_from_slice(&[0, 0, 0, 0]);
                    } else {
                        dst_row[i] = 255 - r;
                        dst_row[i + 1] = 255 - g;
                        dst_row[i + 2] = 255 - b;
                        dst_row[i + 3] = 255;
                    }
                }
            }
            Some((width, height, rgba))
        }
    }
}

/// Encodes a TypeCursor (108) payload matching apps/client/internal/status/ui/src/lib/macRemote/cursor.ts:
/// [w u16 BE][h u16 BE][hot_x u16 BE][hot_y u16 BE][per_point_x100 u16 BE][RGBA].
/// Downscales cursors larger than 128x128 to fit browser cursor limits.
pub fn encode_cursor_payload(
    w: u32,
    h: u32,
    hot_x: u32,
    hot_y: u32,
    per_point_x100: u16,
    rgba: &[u8],
) -> Option<Vec<u8>> {
    if w == 0 || h == 0 || per_point_x100 == 0 || rgba.len() != (w as usize) * (h as usize) * 4 {
        return None;
    }
    let (ow, oh, ohx, ohy, scaled_rgba): (u16, u16, u16, u16, Vec<u8>) = if w > 128 || h > 128 {
        let max_dim = w.max(h);
        let nw = ((w * 128) / max_dim).clamp(1, 128);
        let nh = ((h * 128) / max_dim).clamp(1, 128);
        let mut out = vec![0u8; (nw as usize) * (nh as usize) * 4];
        for y in 0..nh {
            let sy = ((y as u64 * h as u64) / nh as u64).min(h as u64 - 1) as usize;
            for x in 0..nw {
                let sx = ((x as u64 * w as u64) / nw as u64).min(w as u64 - 1) as usize;
                let si = (sy * w as usize + sx) * 4;
                let di = (y as usize * nw as usize + x as usize) * 4;
                out[di..di + 4].copy_from_slice(&rgba[si..si + 4]);
            }
        }
        let nhx = ((hot_x as u64 * nw as u64) / w as u64).min(nw as u64 - 1) as u16;
        let nhy = ((hot_y as u64 * nh as u64) / h as u64).min(nh as u64 - 1) as u16;
        (nw as u16, nh as u16, nhx, nhy, out)
    } else {
        (
            w as u16,
            h as u16,
            hot_x.min(w - 1) as u16,
            hot_y.min(h - 1) as u16,
            rgba.to_vec(),
        )
    };
    let mut out = Vec::with_capacity(10 + scaled_rgba.len());
    out.extend_from_slice(&ow.to_be_bytes());
    out.extend_from_slice(&oh.to_be_bytes());
    out.extend_from_slice(&ohx.to_be_bytes());
    out.extend_from_slice(&ohy.to_be_bytes());
    out.extend_from_slice(&per_point_x100.to_be_bytes());
    out.extend_from_slice(&scaled_rgba);
    Some(out)
}

/// Encodes a hidden-cursor signal in TypeCursor (108): 10 zero bytes (w=0, h=0).
/// The frontend interprets w==0 && h==0 as CSS `cursor: none`.
pub fn encode_hidden_cursor_payload() -> Vec<u8> {
    vec![0u8; 10]
}

/// Produces a stable non-zero display ID from a Windows GDI device name (e.g. `\\.\DISPLAY1` -> 1).
/// Survives hot-plug / monitor re-enumeration without renumbering unaffected displays.
pub fn stable_display_id(device_name: &str) -> u32 {
    let trimmed = device_name.trim_end_matches('\0');
    if let Some(pos) = trimmed.to_ascii_uppercase().rfind("DISPLAY") {
        let digits = &trimmed[pos + 7..];
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(n) = digits.parse::<u32>() {
                if n > 0 {
                    return n;
                }
            }
        }
    }
    // Deterministic FNV-1a hash fallback mapped to 1..=0x7FFF_FFFF.
    let mut h: u32 = 2166136261;
    for b in trimmed.as_bytes() {
        h ^= *b as u32;
        h = h.wrapping_mul(16777619);
    }
    (h & 0x7FFF_FFFF).max(1)
}

/// Rotates a tightly-packed or strided BGRA frame clockwise by `deg` (90, 180, 270)
/// to match Windows upright desktop coordinates when DXGI Output Rotation is active.
pub fn rotate_bgra(
    src: &[u8],
    pitch: u32,
    w: u32,
    h: u32,
    deg: u16,
) -> Option<(u32, u32, Vec<u8>)> {
    if w == 0 || h == 0 || (pitch as usize) < (w as usize) * 4 {
        return None;
    }
    let need = (pitch as usize).checked_mul(h as usize)?;
    if src.len() < need {
        return None;
    }
    let (ow, oh) = match deg {
        90 | 270 => (h, w),
        180 => (w, h),
        _ => return None,
    };
    let mut out = vec![0u8; (ow as usize) * (oh as usize) * 4];
    let sp = pitch as usize;
    let ow_u = ow as usize;
    let w_u = w as usize;
    let h_u = h as usize;
    for sy in 0..h_u {
        let row = &src[sy * sp..sy * sp + w_u * 4];
        for sx in 0..w_u {
            let (dx, dy) = match deg {
                90 => (h_u - 1 - sy, sx),
                180 => (w_u - 1 - sx, h_u - 1 - sy),
                270 => (sy, w_u - 1 - sx),
                _ => unreachable!(),
            };
            let si = sx * 4;
            let di = (dy * ow_u + dx) * 4;
            out[di..di + 4].copy_from_slice(&row[si..si + 4]);
        }
    }
    Some((ow, oh, out))
}

/// Maps normalized coordinates (0..=65535) within a specific display rect `(dx, dy, dw, dh)`
/// into absolute Windows virtual desktop coordinates (0..=65535) for SendInput(MOUSEEVENTF_VIRTUALDESK).
pub fn map_display_norm_to_virtual_desktop(
    x_norm: u16,
    y_norm: u16,
    disp: (i32, i32, u32, u32),
    vdesk: (i32, i32, i32, i32),
) -> (i32, i32) {
    let (dx, dy, dw, dh) = disp;
    let (vx, vy, vw, vh) = vdesk;
    if dw == 0 || dh == 0 || vw <= 1 || vh <= 1 {
        return (x_norm as i32, y_norm as i32);
    }
    if dx == vx && dy == vy && dw as i32 == vw && dh as i32 == vh {
        return (x_norm as i32, y_norm as i32);
    }
    let px = dx as f64 + (x_norm as f64 / 65535.0) * ((dw - 1) as f64);
    let py = dy as f64 + (y_norm as f64 / 65535.0) * ((dh - 1) as f64);
    let mx = (((px - vx as f64) / ((vw - 1) as f64)) * 65535.0)
        .round()
        .clamp(0.0, 65535.0) as i32;
    let my = (((py - vy as f64) / ((vh - 1) as f64)) * 65535.0)
        .round()
        .clamp(0.0, 65535.0) as i32;
    (mx, my)
}

/// A caret, a spinner, a counter: at most a thousandth of the screen (45x45 pixels of 1920x1080).
pub fn tiny_change(changed: u64, width: u32, height: u32) -> bool {
    changed <= width as u64 * height as u64 / 1000
}

/// Whether a changed picture has to be encoded again for a while to become sharp. One frame's share
/// of the bitrate carries a small change whole, at about 3 bits a pixel for text.
pub fn needs_sharpening(changed: u64, width: u32, height: u32, bitrate: u32, fps: u32) -> bool {
    changed > sent_at_once(width, height, bitrate, fps)
}

/// The most pixels that may change without having to be sharpened.
pub fn sent_at_once(width: u32, height: u32, bitrate: u32, fps: u32) -> u64 {
    (width as u64 * height as u64 / 1000).max((bitrate / fps.max(1) / 3) as u64)
}

/// Keeps an almost still picture from being sent at the full frame rate.
///
/// A blinking caret, a spinner or an application repainting what is already there delivers new
/// frames all the time. After a run of frames that changed next to nothing, with nobody typing or
/// pointing, the picture is sampled four times a second. A real change, or any input, brings the full
/// rate back. How much changed shows in the pixels that differ and in the size of what the encoder
/// puts out; the size alone does not do, since at a constant bitrate some encoders (NVENC) fill
/// every frame with several kilobytes even when nothing changed (measured 2026-12-26).
#[derive(Default)]
pub struct Quiet {
    /// The next output is a tiny change of a picture that is already sharp.
    tiny_next: bool,
    tiny_run: u32,
    last_input: Option<std::time::Instant>,
    /// When the screen last delivered new pictures, at most `BUSY` of them.
    pictures: std::collections::VecDeque<std::time::Instant>,
}

impl Quiet {
    /// Tiny frames in a row before slowing down: long enough for a still picture to have sharpened.
    const TINY_RUN: u32 = 30;
    pub const PERIOD: std::time::Duration = std::time::Duration::from_millis(250);
    const AFTER_INPUT: std::time::Duration = std::time::Duration::from_secs(1);

    /// This many new pictures within a second are motion that has to stay smooth.
    const BUSY: usize = 15;

    /// The screen delivered a new picture; repeats of the last one do not count.
    pub fn picture(&mut self, now: std::time::Instant) {
        if self.pictures.len() == Self::BUSY {
            self.pictures.pop_front();
        }
        self.pictures.push_back(now);
    }

    /// Whether there is time to look closely at what changed: nobody is typing or pointing, and
    /// new pictures are rare. Otherwise the milliseconds it takes could cost a frame.
    pub fn calm(&self, now: std::time::Instant) -> bool {
        let within = |at: std::time::Instant, d| now.saturating_duration_since(at) < d;
        !self.last_input.is_some_and(|at| within(at, Self::AFTER_INPUT))
            && !(self.pictures.len() == Self::BUSY
                && within(self.pictures[0], std::time::Duration::from_secs(1)))
    }

    pub fn input(&mut self, now: std::time::Instant) {
        self.last_input = Some(now);
    }

    /// A picture goes to the encoder. `tiny`: all it adds to a sharp picture is a tiny change.
    pub fn encoding(&mut self, tiny: bool) {
        self.tiny_next = tiny;
    }

    /// Key frames are large whatever the picture does, so they say nothing.
    pub fn output(&mut self, bytes: usize, keyframe: bool, width: u32, height: u32) {
        let tiny_change = std::mem::take(&mut self.tiny_next);
        if keyframe {
            return;
        }
        let tiny = (width as usize * height as usize / 2000).max(1500);
        self.tiny_run = if tiny_change || bytes < tiny {
            self.tiny_run.saturating_add(1)
        } else {
            0
        };
    }

    /// A new starting point (key frame, higher bitrate) has yet to be sharpened. Small frames seen
    /// before it, perhaps only small because the bitrate was, must not hold that back.
    pub fn restart(&mut self) {
        self.tiny_run = 0;
        self.tiny_next = false;
    }

    pub fn slowed(&self, now: std::time::Instant) -> bool {
        self.tiny_run >= Self::TINY_RUN
            && self
                .last_input
                .is_none_or(|at| now.saturating_duration_since(at) >= Self::AFTER_INPUT)
    }

    /// Whether a changed picture is to be encoded now, the last one having been at `last`.
    pub fn due(&self, now: std::time::Instant, last: Option<std::time::Instant>) -> bool {
        !self.slowed(now)
            || last.is_none_or(|at| now.saturating_duration_since(at) >= Self::PERIOD)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_almost_still_picture_slows_down() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut q = super::Quiet::default();
        for _ in 0..29 {
            q.output(1900, false, 3840, 2160);
        }
        assert!(!q.slowed(at(0)) && q.due(at(10), Some(at(0))));
        q.output(1900, false, 3840, 2160);
        assert!(q.slowed(at(0)));
        assert!(!q.due(at(100), Some(at(0))) && q.due(at(250), Some(at(0))));
        // A key frame says nothing; typing or a real change brings the full rate back.
        q.output(400_000, true, 3840, 2160);
        assert!(q.slowed(at(0)));
        q.input(at(1000));
        assert!(!q.slowed(at(1500)) && q.slowed(at(2000)));
        q.output(40_000, false, 3840, 2160);
        assert!(!q.slowed(at(3000)));
        // Nor may what was small before a fresh key frame keep that one from being sharpened.
        for _ in 0..30 {
            q.output(400, false, 3840, 2160);
        }
        assert!(q.slowed(at(3000)));
        q.restart();
        assert!(!q.slowed(at(3000)));
    }

    #[test]
    fn motion_and_typing_leave_no_time_to_look_closely() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        // Ten seconds of motion: only its first moment, before it is known to be motion, is calm.
        for fps in [24u64, 60, 120] {
            let mut q = super::Quiet::default();
            let calm = (0..fps * 10)
                .filter(|i| {
                    q.picture(at(i * 1000 / fps));
                    q.calm(at(i * 1000 / fps))
                })
                .count();
            assert_eq!(calm, 14, "{fps} fps");
        }
        // A clock and a counter are calm throughout, unless somebody is typing.
        for every in [1000, 100] {
            let mut q = super::Quiet::default();
            for i in 0..100 {
                q.picture(at(i * every));
                assert!(q.calm(at(i * every)));
            }
            let end = 99 * every;
            q.input(at(end));
            assert!(!q.calm(at(end + 999)) && q.calm(at(end + 1000)));
        }
    }

    #[test]
    fn a_small_change_is_sent_once_and_a_big_one_is_sharpened() {
        let sharpen = |changed, bitrate| super::needs_sharpening(changed, 1920, 1080, bitrate, 60);
        // The counter in a chat window, 78x19 pixels once a second (real desktop, 2026-12-26).
        assert!(!sharpen(78 * 19, 6_000_000) && !sharpen(78 * 19, 200_000));
        assert!(!sharpen(200 * 100, 6_000_000) && sharpen(200 * 100, 800_000));
        assert!(sharpen(1200 * 700, 6_000_000) && sharpen(1920 * 1080, 50_000_000));
        assert!(sharpen(u64::MAX, 50_000_000)); // not known
    }

    #[test]
    fn a_spinner_slows_down_although_the_encoder_fills_every_frame() {
        use std::time::Instant;
        let now = Instant::now();
        let mut q = super::Quiet::default();
        let spin = |q: &mut super::Quiet, frames| {
            for _ in 0..frames {
                q.encoding(super::tiny_change(24 * 24, 1920, 1080));
                q.output(12_000, false, 1920, 1080);
            }
        };
        spin(&mut q, 30);
        assert!(q.slowed(now));
        // A real change, or repeats that sharpen one, are not tiny however often they come.
        q.encoding(super::tiny_change(400 * 300, 1920, 1080));
        q.output(12_000, false, 1920, 1080);
        assert!(!q.slowed(now));
        for _ in 0..60 {
            q.encoding(false);
            q.output(12_000, false, 1920, 1080);
        }
        assert!(!q.slowed(now));
    }

    use super::*;

    #[test]
    fn generation_monotonic_with_min_generation() {
        let mut g = GenerationTracker::default();
        assert_eq!(g.allocate_next(1), 1);
        assert_eq!(g.allocate_next(1), 2);
        assert_eq!(g.allocate_next(5), 5);
        assert_eq!(g.allocate_next(3), 6);
        assert_eq!(g.current(), 6);
    }

    #[test]
    fn parse_input_events_and_hid_mapping() {
        let mut key_buf = [0u8; 8];
        key_buf[0] = 6;
        key_buf[1..3].copy_from_slice(&0x004Fu16.to_be_bytes()); // Right Arrow
        key_buf[3] = 1;
        key_buf[4..8].copy_from_slice(&0x0000_0001u32.to_be_bytes());
        assert_eq!(
            parse_input_event(&key_buf),
            Some(InputEvent::KeyHID {
                usage: 0x4F,
                down: true,
                modifiers: 1
            })
        );
        assert_eq!(hid_usage_to_scancode(0x4F), Some((0x4D, true)));
        assert_eq!(hid_usage_to_scancode(0xE3), Some((0x5B, true)));

        let mut text = vec![5u8];
        text.extend_from_slice("你好".as_bytes());
        assert_eq!(parse_input_event(&text), Some(InputEvent::Text("你好".into())));

        assert_eq!(scaled_even_dimensions(3840, 2160, 2560), (2560, 1440));
        assert_eq!(scaled_even_dimensions(639, 371, 0), (638, 370));
    }

    #[test]
    fn cursor_conversion_and_wire_encoding_match_frontend() {
        // 2x1 monochrome cursor: pixel0=(and=0,xor=0 -> black), pixel1=(and=1,xor=0 -> transparent)
        // AND row: 0b0100_0000 = 0x40; XOR row: 0x00
        let (w, h, rgba) =
            convert_dxgi_pointer_to_rgba(CursorShapeKind::Monochrome, 2, 2, 1, &[0x40, 0x00])
                .expect("monochrome");
        assert_eq!((w, h), (2, 1));
        assert_eq!(rgba, vec![0, 0, 0, 255, 0, 0, 0, 0]);

        // Color BGRA -> RGBA
        let (cw, ch, crgba) = convert_dxgi_pointer_to_rgba(
            CursorShapeKind::Color,
            1,
            1,
            4,
            &[10, 20, 30, 255],
        )
        .expect("color");
        assert_eq!((cw, ch), (1, 1));
        assert_eq!(crgba, vec![30, 20, 10, 255]);

        let wire = encode_cursor_payload(2, 1, 1, 0, 100, &rgba).expect("encode");
        assert_eq!(wire.len(), 10 + 8);
        assert_eq!(u16::from_be_bytes([wire[0], wire[1]]), 2);
        assert_eq!(u16::from_be_bytes([wire[2], wire[3]]), 1);
        assert_eq!(u16::from_be_bytes([wire[4], wire[5]]), 1);
        assert_eq!(u16::from_be_bytes([wire[6], wire[7]]), 0);
        assert_eq!(u16::from_be_bytes([wire[8], wire[9]]), 100);
        assert_eq!(&wire[10..], rgba.as_slice());

        // Oversized 256x256 cursor downscales to 128x128
        let big = vec![255u8; 256 * 256 * 4];
        let big_wire = encode_cursor_payload(256, 256, 128, 64, 100, &big).expect("big");
        assert_eq!(u16::from_be_bytes([big_wire[0], big_wire[1]]), 128);
        assert_eq!(u16::from_be_bytes([big_wire[2], big_wire[3]]), 128);
        assert_eq!(u16::from_be_bytes([big_wire[4], big_wire[5]]), 64);
        assert_eq!(u16::from_be_bytes([big_wire[6], big_wire[7]]), 32);
    }

    #[test]
    fn multi_monitor_virtual_desktop_mapping() {
        // Two side-by-side 1920x1080 monitors: left at (-1920, 0), main at (0, 0) -> vdesk (-1920, 0, 3840, 1080)
        let vdesk = (-1920, 0, 3840, 1080);
        let left_disp = (-1920, 0, 1920, 1080);
        let main_disp = (0, 0, 1920, 1080);

        assert_eq!(map_display_norm_to_virtual_desktop(0, 0, left_disp, vdesk), (0, 0));
        let (mid_x, mid_y) = map_display_norm_to_virtual_desktop(0, 32768, main_disp, vdesk);
        assert!((mid_x - 32776).abs() <= 20, "mid_x={mid_x}");
        assert!((mid_y - 32768).abs() <= 2, "mid_y={mid_y}");
        assert_eq!(map_display_norm_to_virtual_desktop(65535, 65535, main_disp, vdesk), (65535, 65535));
    }

    #[test]
    fn stable_display_id_hidden_cursor_and_rotation() {
        assert_eq!(stable_display_id(r"\\.\DISPLAY1"), 1);
        assert_eq!(stable_display_id(r"\\.\DISPLAY4"), 4);
        assert!(stable_display_id("custom-monitor") >= 1);
        assert_eq!(encode_hidden_cursor_payload(), vec![0u8; 10]);

        // 2x1 BGRA: pixel(0,0)=[1,2,3,4], pixel(1,0)=[5,6,7,8]
        let src = [1, 2, 3, 4, 5, 6, 7, 8];
        // Rotate 90 CW -> 1x2: (0,0)=[1,2,3,4], (0,1)=[5,6,7,8]
        let (rw, rh, r90) = rotate_bgra(&src, 8, 2, 1, 90).expect("rot90");
        assert_eq!((rw, rh), (1, 2));
        assert_eq!(r90, vec![1, 2, 3, 4, 5, 6, 7, 8]);

        // Rotate 270 CW -> 1x2: (0,0)=[5,6,7,8], (0,1)=[1,2,3,4]
        let (rw2, rh2, r270) = rotate_bgra(&src, 8, 2, 1, 270).expect("rot270");
        assert_eq!((rw2, rh2), (1, 2));
        assert_eq!(r270, vec![5, 6, 7, 8, 1, 2, 3, 4]);

        // Rotate 180 -> 2x1: swapped
        let (rw3, rh3, r180) = rotate_bgra(&src, 8, 2, 1, 180).expect("rot180");
        assert_eq!((rw3, rh3), (2, 1));
        assert_eq!(r180, vec![5, 6, 7, 8, 1, 2, 3, 4]);
    }
}
