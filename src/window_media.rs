#![cfg_attr(not(target_os = "android"), allow(dead_code))]
//! Controller-side single-app window mode media: routes reassembled window streams
//! (`stream_id` 1..=255) from core's [`WindowFrameSink`] to one dedicated decoder worker per
//! stream, each rendering onto the Kotlin `Surface` bound through `Core.attachWindowSurface`.
//!
//! The sink runs synchronously on the session thread, so it only enqueues: a full queue drops the
//! frame and asks the host for a fresh IDR instead of blocking. IDR requests and decoded-IDR
//! acknowledgements are collected here and flushed to the session by `poll_session_updates`.

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;

use rc_session::{WindowEncodedFrame, WindowFrameSink};

/// Frames buffered per window stream before the sink starts dropping and requesting an IDR.
const STREAM_QUEUE_DEPTH: usize = 3;

/// Outcome of handing one frame to a window decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowDecodeOutcome {
    /// Frame was queued to the codec.
    Decoded,
    /// Decoder needs an IDR before it can continue (reference chain broken or codec reset).
    NeedKeyframe,
    /// No surface bound for this stream; frame discarded.
    NoSurface,
}

/// Decoder backend for one window stream; the Android build wraps `AndroidSurfaceDecoder`.
pub(crate) trait WindowStreamDecoder: Send {
    fn decode(&mut self, frame: &WindowEncodedFrame) -> WindowDecodeOutcome;
}

#[derive(Default)]
struct PendingSignals {
    idr_requests: Vec<u8>,
    idr_decoded: Vec<(u8, u64)>,
}

struct StreamEntry {
    tx: SyncSender<WindowEncodedFrame>,
    worker: Option<JoinHandle<()>>,
    #[cfg(target_os = "android")]
    surface: Arc<crate::ndk_media::WindowSurfaceCell>,
}

impl StreamEntry {
    fn shutdown(mut self) {
        drop(self.tx);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

type DecoderFactory = dyn Fn(u8, &StreamResources) -> Box<dyn WindowStreamDecoder> + Send + Sync;

/// Per-stream resources handed to the decoder factory.
pub(crate) struct StreamResources {
    #[cfg(target_os = "android")]
    pub surface: Arc<crate::ndk_media::WindowSurfaceCell>,
}

struct Registry {
    streams: HashMap<u8, StreamEntry>,
    pending: Arc<Mutex<PendingSignals>>,
    factory: Arc<DecoderFactory>,
}

impl Registry {
    fn new(factory: Arc<DecoderFactory>) -> Self {
        Self {
            streams: HashMap::new(),
            pending: Arc::new(Mutex::new(PendingSignals::default())),
            factory,
        }
    }

    fn entry(&mut self, stream_id: u8) -> &mut StreamEntry {
        let pending = Arc::clone(&self.pending);
        let factory = Arc::clone(&self.factory);
        self.streams.entry(stream_id).or_insert_with(|| {
            let resources = StreamResources {
                #[cfg(target_os = "android")]
                surface: Arc::new(crate::ndk_media::WindowSurfaceCell::new()),
            };
            let decoder = factory(stream_id, &resources);
            let (tx, rx) = mpsc::sync_channel(STREAM_QUEUE_DEPTH);
            let worker = std::thread::Builder::new()
                .name(format!("rc-win-dec-{stream_id}"))
                .spawn(move || run_stream_worker(stream_id, rx, decoder, pending))
                .ok();
            StreamEntry {
                tx,
                worker,
                #[cfg(target_os = "android")]
                surface: resources.surface,
            }
        })
    }

    fn deliver(&mut self, frame: WindowEncodedFrame) {
        let stream_id = frame.stream_id;
        if stream_id == 0 {
            return;
        }
        let result = self.entry(stream_id).tx.try_send(frame);
        match result {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => push_idr_request(&self.pending, stream_id),
            Err(TrySendError::Disconnected(_)) => {
                if let Some(e) = self.streams.remove(&stream_id) {
                    e.shutdown();
                }
                push_idr_request(&self.pending, stream_id);
            }
        }
    }

    fn release(&mut self, stream_id: u8) {
        if let Some(e) = self.streams.remove(&stream_id) {
            e.shutdown();
        }
    }

    fn reset(&mut self) {
        for (_, e) in self.streams.drain() {
            e.shutdown();
        }
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = PendingSignals::default();
    }

    fn drain(&self) -> (Vec<u8>, Vec<(u8, u64)>) {
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        (
            std::mem::take(&mut p.idr_requests),
            std::mem::take(&mut p.idr_decoded),
        )
    }
}

fn push_idr_request(pending: &Mutex<PendingSignals>, stream_id: u8) {
    let mut p = pending.lock().unwrap_or_else(|e| e.into_inner());
    if !p.idr_requests.contains(&stream_id) {
        p.idr_requests.push(stream_id);
    }
}

fn run_stream_worker(
    stream_id: u8,
    rx: Receiver<WindowEncodedFrame>,
    mut decoder: Box<dyn WindowStreamDecoder>,
    pending: Arc<Mutex<PendingSignals>>,
) {
    while let Ok(frame) = rx.recv() {
        match decoder.decode(&frame) {
            WindowDecodeOutcome::Decoded if frame.is_idr => {
                pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .idr_decoded
                    .push((stream_id, frame.frame_seq.0));
            }
            WindowDecodeOutcome::NeedKeyframe => push_idr_request(&pending, stream_id),
            WindowDecodeOutcome::Decoded | WindowDecodeOutcome::NoSurface => {}
        }
    }
}

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();

fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(|| Mutex::new(Registry::new(Arc::new(platform_decoder))))
}

fn with_registry<R>(f: impl FnOnce(&mut Registry) -> R) -> R {
    f(&mut registry().lock().unwrap_or_else(|e| e.into_inner()))
}

/// Sink installed on every controller session via `SessionHandle::set_window_frame_sink`.
pub fn frame_sink() -> WindowFrameSink {
    Arc::new(|frame| with_registry(|r| r.deliver(frame)))
}

/// Stops all window decoders (session closed or replaced).
pub fn reset() {
    with_registry(Registry::reset);
}

/// Stops the decoder for one stream (window closed or its surface went away).
#[cfg(not(target_os = "android"))]
pub fn release_stream(stream_id: u8) {
    with_registry(|r| r.release(stream_id));
}

/// Returns `(streams needing an IDR, decoded IDRs as (stream_id, frame_seq))` since the last call.
pub fn drain_signals() -> (Vec<u8>, Vec<(u8, u64)>) {
    with_registry(|r| r.drain())
}

/// Binds (or with null, unbinds) the native window for `stream_id`; ownership of one reference moves in.
#[cfg(target_os = "android")]
pub fn attach_window(stream_id: u8, window: *mut crate::ndk_media::sys::ANativeWindow) {
    if stream_id == 0 {
        if !window.is_null() {
            unsafe { crate::ndk_media::sys::ANativeWindow_release(window) };
        }
        return;
    }
    with_registry(|r| {
        if window.is_null() {
            r.release(stream_id);
            return;
        }
        r.entry(stream_id).surface.replace(window);
        push_idr_request(&r.pending, stream_id);
    });
}

#[cfg(target_os = "android")]
fn platform_decoder(_stream_id: u8, res: &StreamResources) -> Box<dyn WindowStreamDecoder> {
    Box::new(android::AndroidWindowDecoder::new(Arc::clone(&res.surface)))
}

#[cfg(not(target_os = "android"))]
fn platform_decoder(_stream_id: u8, _res: &StreamResources) -> Box<dyn WindowStreamDecoder> {
    struct Discard;
    impl WindowStreamDecoder for Discard {
        fn decode(&mut self, _frame: &WindowEncodedFrame) -> WindowDecodeOutcome {
            WindowDecodeOutcome::NoSurface
        }
    }
    Box::new(Discard)
}

#[cfg(target_os = "android")]
mod android {
    use std::sync::Arc;

    use rc_decode::{DecodeOutput, Decoder};
    use rc_encode::Codec;
    use rc_types::FrameKind;

    use super::{WindowDecodeOutcome, WindowEncodedFrame, WindowStreamDecoder};
    use crate::ndk_media::{AndroidSurfaceDecoder, WindowDecoderCounters, WindowSurfaceCell};

    pub(super) struct AndroidWindowDecoder {
        surface: Arc<WindowSurfaceCell>,
        counters: Arc<WindowDecoderCounters>,
        decoder: Option<(Codec, AndroidSurfaceDecoder)>,
    }

    impl AndroidWindowDecoder {
        pub(super) fn new(surface: Arc<WindowSurfaceCell>) -> Self {
            Self {
                surface,
                counters: Arc::new(WindowDecoderCounters::default()),
                decoder: None,
            }
        }
    }

    impl WindowStreamDecoder for AndroidWindowDecoder {
        fn decode(&mut self, frame: &WindowEncodedFrame) -> WindowDecodeOutcome {
            if !self.surface.has_window() {
                // Release the codec while hidden; re-binding requests a fresh IDR.
                self.decoder = None;
                return WindowDecodeOutcome::NoSurface;
            }
            if self.decoder.as_ref().map(|(c, _)| *c) != Some(frame.codec) {
                self.decoder = Some((
                    frame.codec,
                    AndroidSurfaceDecoder::new_for_window(
                        1920,
                        1080,
                        frame.codec,
                        Arc::clone(&self.surface),
                        Arc::clone(&self.counters),
                    ),
                ));
            }
            let Some((_, dec)) = self.decoder.as_mut() else {
                return WindowDecodeOutcome::NeedKeyframe;
            };
            let kind = if frame.is_idr {
                FrameKind::Idr
            } else {
                FrameKind::P
            };
            match dec.decode(&frame.data, kind, frame.encode_done_ts) {
                Ok(DecodeOutput::NeedKeyframe) => WindowDecodeOutcome::NeedKeyframe,
                Ok(_) => WindowDecodeOutcome::Decoded,
                Err(_) => {
                    self.decoder = None;
                    WindowDecodeOutcome::NeedKeyframe
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "window_media_tests.rs"]
mod tests;
