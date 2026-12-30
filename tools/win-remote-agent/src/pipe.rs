//! Full-duplex framed IPC transport over Windows Named Pipes (FILE_FLAG_OVERLAPPED)
//! or TCP loopback (for local debugging).

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_IO_PENDING, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_SHARE_NONE, OPEN_EXISTING,
};
use windows::Win32::System::Threading::CreateEventW;
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

use crate::protocol::{
    daemon_frame_limit, Frame, FLAG_KEYFRAME, TYPE_AUDIO, TYPE_PONG, TYPE_STATS,
    TYPE_VIDEO_CONFIG, TYPE_VIDEO_V1, TYPE_VIDEO_V2,
};

const OUTBOUND_QUEUE_CAPACITY: usize = 32;

fn is_media_frame(frame_type: u8) -> bool {
    frame_type == TYPE_VIDEO_V1 || frame_type == TYPE_VIDEO_V2
}

struct OutboundInner {
    items: VecDeque<Frame>,
    closed: bool,
    waiting_key: bool,
}

/// Bound both control and video backlog. Never resume a broken GOP on a delta.
#[derive(Clone)]
pub struct OutboundQueue {
    cap: usize,
    inner: Arc<(Mutex<OutboundInner>, Condvar)>,
    media_evicted: Arc<AtomicBool>,
}

impl OutboundQueue {
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(4),
            inner: Arc::new((
                Mutex::new(OutboundInner {
                    items: VecDeque::with_capacity(cap.max(4)),
                    closed: false,
                    waiting_key: false,
                }),
                Condvar::new(),
            )),
            media_evicted: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn send(&self, frame: Frame) -> Result<(), ()> {
        let (lock, cv) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return Err(());
        }

        let ty = frame.frame_type;
        if ty == TYPE_AUDIO {
            if guard.items.len() >= self.cap {
                // Shed excess audio frames silently without disturbing video GOP state.
                return Ok(());
            }
            guard.items.push_back(frame);
            cv.notify_one();
            return Ok(());
        }
        let media = is_media_frame(ty);
        let key = media
            && frame
                .payload
                .get(16)
                .is_some_and(|b| b & FLAG_KEYFRAME != 0);
        if matches!(ty, TYPE_STATS | TYPE_PONG) {
            guard.items.retain(|f| f.frame_type != ty);
            if guard.items.len() >= self.cap {
                return Ok(());
            }
        }
        if guard.items.len() >= self.cap {
            // Evict audio first under backpressure before touching video frames.
            guard.items.retain(|f| f.frame_type != TYPE_AUDIO);
        }
        if ty == TYPE_VIDEO_CONFIG || guard.items.len() >= self.cap {
            let before = guard.items.len();
            guard.items.retain(|f| !is_media_frame(f.frame_type));
            if before != guard.items.len() || ty == TYPE_VIDEO_CONFIG {
                guard.waiting_key = true;
                self.media_evicted.store(true, Ordering::Release);
            }
        }
        if guard.items.len() >= self.cap {
            guard
                .items
                .retain(|f| !matches!(f.frame_type, TYPE_PONG | TYPE_STATS));
        }
        if media && (guard.items.len() >= self.cap || (guard.waiting_key && !key)) {
            guard.waiting_key = true;
            self.media_evicted.store(true, Ordering::Release);
            return Err(());
        }
        if guard.items.len() >= self.cap {
            // No safe eviction left. Surface a transport failure instead of losing control state.
            guard.closed = true;
            cv.notify_all();
            return Err(());
        }
        if key {
            guard.waiting_key = false;
            self.media_evicted.store(false, Ordering::Release);
        }
        guard.items.push_back(frame);
        cv.notify_one();
        Ok(())
    }

    pub fn pop(&self) -> Option<Frame> {
        let (lock, cv) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(f) = guard.items.pop_front() {
                return Some(f);
            }
            if guard.closed {
                return None;
            }
            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub fn closed(&self) -> bool {
        self.inner
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .closed
    }

    pub fn close(&self) {
        let (lock, cv) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        cv.notify_all();
    }

    /// Returns true once if any video frame was evicted/dropped due to downstream backpressure.
    pub fn take_media_evicted(&self) -> bool {
        self.media_evicted.swap(false, Ordering::AcqRel)
    }
}

struct OwnedHandle(HANDLE);
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CancelIoEx(self.0, None);
            let _ = CloseHandle(self.0);
        }
    }
}

fn overlapped_read_exact(handle: HANDLE, ev: HANDLE, dst: &mut [u8]) -> Result<(), String> {
    let mut off = 0usize;
    while off < dst.len() {
        let mut ov = OVERLAPPED::default();
        ov.hEvent = ev;
        let mut read_now: u32 = 0;
        let slice = &mut dst[off..];
        let res = unsafe { ReadFile(handle, Some(slice), Some(&mut read_now), Some(&mut ov)) };
        if let Err(e) = res {
            let last = unsafe { GetLastError() };
            if last != ERROR_IO_PENDING {
                return Err(format!("ReadFile: {e}"));
            }
            unsafe {
                GetOverlappedResult(handle, &ov, &mut read_now, true)
                    .map_err(|e2| format!("GetOverlappedResult(read): {e2}"))?;
            }
        }
        if read_now == 0 {
            return Err("pipe EOF".into());
        }
        off += read_now as usize;
    }
    Ok(())
}

fn overlapped_write_all(handle: HANDLE, ev: HANDLE, src: &[u8]) -> Result<(), String> {
    let mut off = 0usize;
    while off < src.len() {
        let mut ov = OVERLAPPED::default();
        ov.hEvent = ev;
        let mut written: u32 = 0;
        let res =
            unsafe { WriteFile(handle, Some(&src[off..]), Some(&mut written), Some(&mut ov)) };
        if let Err(e) = res {
            let last = unsafe { GetLastError() };
            if last != ERROR_IO_PENDING {
                return Err(format!("WriteFile: {e}"));
            }
            unsafe {
                GetOverlappedResult(handle, &ov, &mut written, true)
                    .map_err(|e2| format!("GetOverlappedResult(write): {e2}"))?;
            }
        }
        if written == 0 {
            return Err("pipe write returned 0".into());
        }
        off += written as usize;
    }
    Ok(())
}

pub struct IpcTransport {
    pub incoming: Receiver<Frame>,
    pub outgoing: OutboundQueue,
    _handle: Option<Arc<OwnedHandle>>,
}

impl Drop for IpcTransport {
    fn drop(&mut self) {
        self.outgoing.close();
    }
}

impl IpcTransport {
    /// Connect to a Windows Named Pipe with FILE_FLAG_OVERLAPPED for deadlock-free full-duplex I/O.
    pub fn connect_pipe(pipe_path: &str) -> Result<Self, String> {
        let wide: Vec<u16> = pipe_path.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            )
            .map_err(|e| format!("CreateFileW({pipe_path}): {e}"))?
        };
        let shared = Arc::new(OwnedHandle(handle));

        let (in_tx, in_rx) = mpsc::sync_channel::<Frame>(64);
        let outgoing = OutboundQueue::new(OUTBOUND_QUEUE_CAPACITY);

        // Reader thread with its own manual-reset OVERLAPPED event
        let r_handle = Arc::clone(&shared);
        thread::spawn(move || {
            let Ok(ev) = (unsafe { CreateEventW(None, true, false, None) }) else {
                return;
            };
            let mut hdr = [0u8; 5];
            loop {
                if overlapped_read_exact(r_handle.0, ev, &mut hdr).is_err() {
                    break;
                }
                let ftype = hdr[0];
                let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
                let Some(limit) = daemon_frame_limit(ftype) else {
                    break;
                };
                if len > limit {
                    break;
                }
                let mut payload = vec![0u8; len];
                if len > 0 && overlapped_read_exact(r_handle.0, ev, &mut payload).is_err() {
                    break;
                }
                if in_tx
                    .send(Frame {
                        frame_type: ftype,
                        payload,
                    })
                    .is_err()
                {
                    break;
                }
            }
            unsafe {
                let _ = CloseHandle(ev);
            }
        });

        // Writer thread with its own manual-reset OVERLAPPED event
        let w_handle = Arc::clone(&shared);
        let w_out = outgoing.clone();
        thread::spawn(move || {
            let Ok(ev) = (unsafe { CreateEventW(None, true, false, None) }) else {
                w_out.close();
                return;
            };
            while let Some(frame) = w_out.pop() {
                let wire = frame.encode();
                if overlapped_write_all(w_handle.0, ev, &wire).is_err() {
                    w_out.close();
                    break;
                }
            }
            unsafe {
                let _ = CloseHandle(ev);
            }
        });

        Ok(Self {
            incoming: in_rx,
            outgoing,
            _handle: Some(shared),
        })
    }

    /// Connect over TCP loopback (useful for standalone local testing).
    pub fn connect_tcp(addr: &str) -> Result<Self, String> {
        let mut reader = TcpStream::connect(addr).map_err(|e| format!("TcpStream({addr}): {e}"))?;
        let _ = reader.set_nodelay(true);
        let mut writer = reader
            .try_clone()
            .map_err(|e| format!("TcpStream clone: {e}"))?;

        let (in_tx, in_rx) = mpsc::sync_channel::<Frame>(64);
        let outgoing = OutboundQueue::new(OUTBOUND_QUEUE_CAPACITY);

        thread::spawn(move || {
            let mut hdr = [0u8; 5];
            loop {
                if reader.read_exact(&mut hdr).is_err() {
                    break;
                }
                let ftype = hdr[0];
                let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
                let Some(limit) = daemon_frame_limit(ftype) else {
                    break;
                };
                if len > limit {
                    break;
                }
                let mut payload = vec![0u8; len];
                if len > 0 && reader.read_exact(&mut payload).is_err() {
                    break;
                }
                if in_tx
                    .send(Frame {
                        frame_type: ftype,
                        payload,
                    })
                    .is_err()
                {
                    break;
                }
            }
        });

        let w_out = outgoing.clone();
        thread::spawn(move || {
            while let Some(frame) = w_out.pop() {
                if writer.write_all(&frame.encode()).is_err() {
                    w_out.close();
                    break;
                }
            }
        });

        Ok(Self {
            incoming: in_rx,
            outgoing,
            _handle: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{TYPE_ERROR, TYPE_STATS};

    #[test]
    fn control_overflow_and_gop_recovery() {
        let q = OutboundQueue::new(4);
        for _ in 0..100 {
            q.send(Frame::empty(TYPE_STATS)).unwrap();
        }
        for _ in 0..3 {
            q.send(Frame::empty(TYPE_VIDEO_V1)).unwrap();
        }
        assert!(q.send(Frame::empty(TYPE_VIDEO_V1)).is_err());
        assert!(q.send(Frame::empty(TYPE_VIDEO_V1)).is_err());
        q.send(Frame {
            frame_type: TYPE_VIDEO_V1,
            payload: vec![1; 17],
        })
        .unwrap();
        assert_eq!(q.pop().unwrap().frame_type, TYPE_STATS);
        assert_eq!(q.pop().unwrap().payload[16], 1);
        for _ in 0..4 {
            q.send(Frame::empty(TYPE_ERROR)).unwrap();
        }
        assert!(q.send(Frame::empty(TYPE_ERROR)).is_err());
        assert!(q.closed());
    }

    #[test]
    fn outbound_queue_evicts_media_preserves_control_fifo_and_flags_recovery() {
        let q = OutboundQueue::new(4);
        assert!(q
            .send(Frame {
                frame_type: TYPE_VIDEO_V2,
                payload: vec![1]
            })
            .is_ok());
        assert!(q
            .send(Frame {
                frame_type: TYPE_STATS,
                payload: vec![2]
            })
            .is_ok());
        assert!(q
            .send(Frame {
                frame_type: TYPE_VIDEO_V2,
                payload: vec![3]
            })
            .is_ok());
        assert!(q
            .send(Frame {
                frame_type: TYPE_VIDEO_V2,
                payload: vec![4]
            })
            .is_ok());
        // Full (4/4): pushing critical control frame evicts media frames and keeps control FIFO.
        assert!(q
            .send(Frame {
                frame_type: TYPE_ERROR,
                payload: vec![5]
            })
            .is_ok());
        assert!(q.take_media_evicted());
        assert!(!q.take_media_evicted());

        let f1 = q.pop().unwrap();
        let f2 = q.pop().unwrap();
        assert_eq!(f1.frame_type, TYPE_STATS);
        assert_eq!(f2.frame_type, TYPE_ERROR);

        // Audio frames are shed first without breaking video GOP or closing the queue.
        let aq = OutboundQueue::new(4);
        aq.send(Frame { frame_type: TYPE_VIDEO_V2, payload: vec![1; 24] }).unwrap();
        aq.send(Frame { frame_type: TYPE_AUDIO, payload: vec![0; 16] }).unwrap();
        aq.send(Frame { frame_type: TYPE_AUDIO, payload: vec![0; 16] }).unwrap();
        aq.send(Frame { frame_type: TYPE_AUDIO, payload: vec![0; 16] }).unwrap();
        // Extra audio frame dropped silently while full.
        assert!(aq.send(Frame { frame_type: TYPE_AUDIO, payload: vec![0; 16] }).is_ok());
        // Video delta evicts queued audio first without flagging media_evicted!
        assert!(aq.send(Frame { frame_type: TYPE_VIDEO_V2, payload: vec![0; 24] }).is_ok());
        assert!(!aq.take_media_evicted());
        assert!(!aq.closed());

        // VideoConfig atomically evicts stale queued media frames.
        assert!(q
            .send(Frame {
                frame_type: TYPE_VIDEO_V2,
                payload: vec![6]
            })
            .is_err());
        assert!(q
            .send(Frame {
                frame_type: TYPE_VIDEO_V2,
                payload: vec![1; 24]
            })
            .is_ok());
        assert!(q
            .send(Frame {
                frame_type: TYPE_VIDEO_CONFIG,
                payload: vec![7]
            })
            .is_ok());
        assert!(q.take_media_evicted());
        let f3 = q.pop().unwrap();
        assert_eq!(f3.frame_type, TYPE_VIDEO_CONFIG);
    }
}
