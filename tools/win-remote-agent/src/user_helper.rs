//! Ordinary-user-token helper process (`calabi-win-remote-host.exe --user-helper`)
//! bidirectional clipboard (text + PNG) and bidirectional file copy (CF_HDROP + calabi-paste).
//!
//! Runs strictly under the active console user's token (never SYSTEM) and communicates with the
//! daemon over a dedicated Named Pipe whose ACL grants access only to LocalSystem and that user.

use std::path::PathBuf;
use std::sync::mpsc::TryRecvError;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::clipboard::{
    is_valid_png, to_protocol_lf, ClipboardEvent, ClipboardWatcher, ClipboardWrite,
};
use crate::files::{
    clear_offer_frame, encode_file_data_frame, refused_offer_frame, FileCancelReq, HostFileReadReq,
    IncomingFileOfferReq, IncomingPasteState, OutgoingFileOffer, PasteBridgeProcess,
};
use crate::pipe::IpcTransport;
use crate::protocol::{
    Frame, CLIPBOARD_LIMIT, TYPE_BYE, TYPE_CLIPBOARD, TYPE_CLIPBOARD_IMAGE, TYPE_FILES_ON,
    TYPE_FILE_CANCEL, TYPE_FILE_DATA, TYPE_FILE_OFFER, TYPE_HOST_CLIPBOARD,
    TYPE_HOST_CLIPBOARD_IMAGE, TYPE_HOST_FILE_DATA, TYPE_HOST_FILE_READ, TYPE_PING, TYPE_PONG,
};

pub fn run_user_helper(
    pipe: Option<String>,
    tcp: Option<String>,
    mut files_enabled: bool,
    synthetic: bool,
) -> Result<(), String> {
    let transport = if let Some(ref p) = pipe {
        IpcTransport::connect_pipe(p)?
    } else {
        IpcTransport::connect_tcp(tcp.as_deref().ok_or("missing --pipe or --tcp")?)?
    };

    if synthetic {
        return run_synthetic_helper(transport, files_enabled);
    }

    let watcher = ClipboardWatcher::start(files_enabled)?;
    if crate::capture::input_desktop() != "default" {
        return Ok(());
    }
    transport
        .outgoing
        .send(Frame::empty(crate::protocol::TYPE_USER_STATE))
        .map_err(|_| "helper ready failed")?;
    let mut offer_sequence = 0;
    let revoke = |offer: &mut Option<OutgoingFileOffer>| {
        if offer.take().is_some() {
            let _ = transport.outgoing.send(clear_offer_frame());
        }
    };
    let mut outgoing_offer: Option<OutgoingFileOffer> = None;
    let paste_state = Arc::new(Mutex::new(IncomingPasteState::default()));
    let mut paste_bridge = PasteBridgeProcess::new(Arc::clone(&paste_state));

    loop {
        if crate::capture::input_desktop() != "default" {
            return Ok(());
        }
        if outgoing_offer.is_some() && !crate::clipboard::sequence_current(offer_sequence) {
            revoke(&mut outgoing_offer);
        }
        if paste_bridge.failed() {
            paste_bridge.stop();
            if let Some(f) = paste_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .fail_offer("bridge_exit")
            {
                let _ = transport.outgoing.send(f);
            }
        }
        // Drain inbound frames from daemon.
        for _ in 0..32 {
            match transport.incoming.try_recv() {
                Ok(frame) => match frame.frame_type {
                    TYPE_PING => {
                        let _ = transport.outgoing.send(Frame::empty(TYPE_PONG));
                    }
                    TYPE_BYE => return Ok(()),
                    TYPE_FILES_ON => {
                        #[derive(serde::Deserialize)]
                        struct FilesOn {
                            on: bool,
                        }
                        if let Ok(req) = serde_json::from_slice::<FilesOn>(&frame.payload) {
                            files_enabled = req.on;
                            watcher.set_files_enabled(req.on);
                            if !req.on {
                                outgoing_offer = None;
                                if let Some(cancel_frame) = paste_state
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .clear_offer("")
                                {
                                    let _ = transport.outgoing.send(cancel_frame);
                                }
                                paste_bridge.stop();
                            }
                        }
                    }
                    TYPE_CLIPBOARD => {
                        if frame.payload.len() <= CLIPBOARD_LIMIT {
                            if let Ok(text) = std::str::from_utf8(&frame.payload) {
                                // Text copy from controller replaces any pending incoming virtual file offer.
                                if let Some(cancel_frame) = paste_state
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .clear_offer("")
                                {
                                    let _ = transport.outgoing.send(cancel_frame);
                                }
                                revoke(&mut outgoing_offer);
                                watcher.write(ClipboardWrite::Text(text.to_owned()));
                            }
                        }
                    }
                    TYPE_CLIPBOARD_IMAGE => {
                        if is_valid_png(&frame.payload) {
                            if let Some(cancel_frame) = paste_state
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clear_offer("")
                            {
                                let _ = transport.outgoing.send(cancel_frame);
                            }
                            revoke(&mut outgoing_offer);
                            watcher.write(ClipboardWrite::Png(frame.payload));
                        }
                    }
                    TYPE_FILE_OFFER if files_enabled => {
                        if let Ok(req) =
                            serde_json::from_slice::<IncomingFileOfferReq>(&frame.payload)
                        {
                            let id = req.offer.clone();
                            let accepted = paste_state
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .take_offer(req);
                            if let Err(reason) = accepted {
                                let mut state =
                                    paste_state.lock().unwrap_or_else(|e| e.into_inner());
                                state.clear_offer("");
                                let _ = transport.outgoing.send(Frame::json(crate::protocol::TYPE_FILE_STATE,
                                    &serde_json::json!({"state":"failed","offer":id,"reason":reason})));
                            } else {
                                revoke(&mut outgoing_offer);
                                if let Err(reason) =
                                    paste_bridge.ensure_started(&transport.outgoing)
                                {
                                    if let Some(f) = paste_state
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .fail_offer(reason)
                                    {
                                        let _ = transport.outgoing.send(f);
                                    }
                                }
                            }
                        }
                    }
                    TYPE_FILE_CANCEL if files_enabled => {
                        if let Ok(req) = serde_json::from_slice::<FileCancelReq>(&frame.payload) {
                            if let Some(cancel_frame) = paste_state
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clear_offer(&req.offer)
                            {
                                let _ = transport.outgoing.send(cancel_frame);
                            }
                        }
                    }
                    TYPE_FILE_DATA if files_enabled => {
                        let frames = paste_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .on_file_data(&frame.payload);
                        for f in frames {
                            let _ = transport.outgoing.send(f);
                        }
                    }
                    TYPE_HOST_FILE_READ if files_enabled => {
                        if let Ok(req) = serde_json::from_slice::<HostFileReadReq>(&frame.payload) {
                            if !crate::clipboard::sequence_current(offer_sequence) {
                                revoke(&mut outgoing_offer);
                            }
                            let reply = match outgoing_offer.as_ref() {
                                Some(offer) => {
                                    let frame = offer.read_frame(&req);
                                    if !crate::clipboard::sequence_current(offer_sequence) {
                                        revoke(&mut outgoing_offer);
                                        encode_file_data_frame(TYPE_HOST_FILE_DATA, req.seq, 2, &[])
                                    } else {
                                        frame
                                    }
                                }
                                None => {
                                    encode_file_data_frame(TYPE_HOST_FILE_DATA, req.seq, 2, &[])
                                }
                            };
                            let _ = transport.outgoing.send(reply);
                        }
                    }
                    _ => {}
                },
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }

        // Drain outbound local clipboard events.
        for _ in 0..16 {
            match watcher.events.try_recv() {
                Ok(ClipboardEvent::Text(text)) => {
                    if !text.is_empty() && text.len() <= CLIPBOARD_LIMIT {
                        let _ = transport.outgoing.send(Frame {
                            frame_type: TYPE_HOST_CLIPBOARD,
                            payload: text.into_bytes(),
                        });
                    }
                }
                Ok(ClipboardEvent::Png(png_bytes)) => {
                    if is_valid_png(&png_bytes) {
                        let _ = transport.outgoing.send(Frame {
                            frame_type: TYPE_HOST_CLIPBOARD_IMAGE,
                            payload: png_bytes,
                        });
                    }
                }
                Ok(ClipboardEvent::Files(paths, seq)) if files_enabled => {
                    if !crate::clipboard::sequence_current(seq) {
                        continue;
                    }
                    offer_sequence = seq;
                    match OutgoingFileOffer::from_paths(&paths) {
                        Ok(Some(offer)) => {
                            let changed = outgoing_offer
                                .as_ref()
                                .map_or(true, |prev| prev.id != offer.id);
                            if changed {
                                let frame = offer.offer_frame();
                                outgoing_offer = Some(offer);
                                let _ = transport.outgoing.send(frame);
                            }
                        }
                        Ok(None) => {
                            if outgoing_offer.take().is_some() {
                                let _ = transport.outgoing.send(clear_offer_frame());
                            }
                        }
                        Err(reason) => {
                            outgoing_offer = None;
                            let _ = transport.outgoing.send(refused_offer_frame(reason));
                        }
                    }
                }
                Ok(ClipboardEvent::ClearedFiles) => {
                    if outgoing_offer.take().is_some() && files_enabled {
                        let _ = transport.outgoing.send(clear_offer_frame());
                    }
                }
                Ok(_) => {}
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }

        if transport.outgoing.closed() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Deterministic in-memory helper mode for E2E tests (never mutates the host's live OS clipboard).
/// Supports:
/// - Text clipboard CRLF->LF roundtrip (`host:<lf>`)
/// - PNG clipboard PNG->CF_DIB->PNG roundtrip
/// - Incoming `TypeFileOffer` -> simulates Explorer pasting file 0 via `IncomingPasteState`,
///   emitting `TypeFileRead(112)`, receiving `TypeFileData(15)`, and emitting `TypeFileState(done)`.
/// - Outgoing file offer from `CALABI_SYNTHETIC_HOST_FILE` env var -> emits `TypeHostFileOffer(114)`
///   and serves `TypeHostFileRead(17)` -> `TypeHostFileData(115)` via real `OutgoingFileOffer`.
fn run_synthetic_helper(transport: IpcTransport, mut files_enabled: bool) -> Result<(), String> {
    transport
        .outgoing
        .send(Frame::empty(crate::protocol::TYPE_USER_STATE))
        .map_err(|_| "helper ready failed")?;
    let mut outgoing_offer: Option<OutgoingFileOffer> = None;
    let mut incoming_paste = IncomingPasteState::default();
    let mut active_paste_target: Option<(String, u64)> = None;

    let publish_synthetic_file = |outgoing_offer: &mut Option<OutgoingFileOffer>| {
        if outgoing_offer.is_some() {
            return;
        }
        if let Ok(path) = std::env::var("CALABI_SYNTHETIC_HOST_FILE") {
            let pb = PathBuf::from(path);
            if let Ok(Some(offer)) = OutgoingFileOffer::from_paths(&[pb]) {
                let f = offer.offer_frame();
                *outgoing_offer = Some(offer);
                let _ = transport.outgoing.send(f);
            }
        }
    };
    if files_enabled {
        publish_synthetic_file(&mut outgoing_offer);
    }

    loop {
        match transport.incoming.recv_timeout(Duration::from_millis(20)) {
            Ok(frame) => match frame.frame_type {
                TYPE_PING => {
                    let _ = transport.outgoing.send(Frame::empty(TYPE_PONG));
                }
                TYPE_BYE => return Ok(()),
                TYPE_FILES_ON => {
                    #[derive(serde::Deserialize)]
                    struct FilesOn {
                        on: bool,
                    }
                    if let Ok(req) = serde_json::from_slice::<FilesOn>(&frame.payload) {
                        files_enabled = req.on;
                        if files_enabled {
                            publish_synthetic_file(&mut outgoing_offer);
                        }
                    }
                }
                TYPE_CLIPBOARD => {
                    if frame.payload.len() <= CLIPBOARD_LIMIT {
                        if let Ok(text) = std::str::from_utf8(&frame.payload) {
                            let lf = to_protocol_lf(text);
                            let reply = format!("host:{lf}");
                            let _ = transport.outgoing.send(Frame {
                                frame_type: TYPE_HOST_CLIPBOARD,
                                payload: reply.into_bytes(),
                            });
                        }
                    }
                }
                TYPE_CLIPBOARD_IMAGE => {
                    if is_valid_png(&frame.payload) {
                        if let Ok(dib) = crate::clipboard::png_to_dib(&frame.payload) {
                            if let Ok(png_back) = crate::clipboard::dib_to_png(&dib) {
                                let _ = transport.outgoing.send(Frame {
                                    frame_type: TYPE_HOST_CLIPBOARD_IMAGE,
                                    payload: png_back,
                                });
                            }
                        }
                    }
                }
                TYPE_FILE_OFFER if files_enabled => {
                    if let Ok(req) = serde_json::from_slice::<IncomingFileOfferReq>(&frame.payload)
                    {
                        let first_size = req.files.first().map(|f| f.size).unwrap_or(0);
                        let offer_id = req.offer.clone();
                        if incoming_paste.take_offer(req).is_ok() && first_size > 0 {
                            active_paste_target = Some((offer_id.clone(), first_size));
                            let (_, frames) = incoming_paste.handle_bridge_line(&format!(
                                "mac_read {offer_id} 0 0 {first_size}"
                            ));
                            for f in frames {
                                let _ = transport.outgoing.send(f);
                            }
                        }
                    }
                }
                TYPE_FILE_DATA if files_enabled => {
                    let frames = incoming_paste.on_file_data(&frame.payload);
                    for f in frames {
                        let _ = transport.outgoing.send(f);
                    }
                    if let Some((ref offer_id, sz)) = active_paste_target.clone() {
                        let (reply, more) = incoming_paste
                            .handle_bridge_line(&format!("mac_read {offer_id} 0 0 {sz}"));
                        for f in more {
                            let _ = transport.outgoing.send(f);
                        }
                        if reply.starts_with("data ") {
                            active_paste_target = None;
                        }
                    }
                }
                TYPE_FILE_CANCEL if files_enabled => {
                    if let Ok(req) = serde_json::from_slice::<FileCancelReq>(&frame.payload) {
                        active_paste_target = None;
                        if let Some(f) = incoming_paste.clear_offer(&req.offer) {
                            let _ = transport.outgoing.send(f);
                        }
                    }
                }
                TYPE_HOST_FILE_READ if files_enabled => {
                    if let Ok(req) = serde_json::from_slice::<HostFileReadReq>(&frame.payload) {
                        let reply = match outgoing_offer.as_ref() {
                            Some(offer) => offer.read_frame(&req),
                            None => encode_file_data_frame(TYPE_HOST_FILE_DATA, req.seq, 2, &[]),
                        };
                        let _ = transport.outgoing.send(reply);
                    }
                }
                _ => {}
            },
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if transport.outgoing.closed() {
                    return Ok(());
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}
