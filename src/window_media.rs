#![cfg_attr(not(target_os = "android"), allow(dead_code))]
//! Controller-side single-app window mode media: routes reassembled window streams
//! (`stream_id` 1..=255) from core's [`WindowFrameSink`] to one dedicated decoder worker per
//! stream, each rendering onto the Kotlin `Surface` bound through `Core.attachWindowSurface`.
//!
//! Invariants:
//! - The sink runs synchronously on the session thread and never blocks: at most
//!   [`STREAM_QUEUE_DEPTH`] frames wait per stream (core's 2-frame queue cap). An overflow drops
//!   the frame, marks the stream as awaiting a keyframe and rejects every following P frame until
//!   an IDR is enqueued, so the decoder never sees a frame whose reference was discarded.
//! - Each sink is bound to the registry generation it was created in; [`reset`] bumps the
//!   generation, so callbacks from a session that is still shutting down cannot recreate workers.
//! - Decoder workers exist only for streams explicitly bound to a surface ([`Registry::entry`],
//!   via `attach_window`); frames for unbound or already-unbound streams are dropped without
//!   creating threads or signals.
//! - Every stream binding owns a liveness flag checked under the signal lock: unbinding purges its
//!   pending IDR requests/acks and a draining worker can no longer publish into a reused ID.
//! - IDR requests track an optional sequence lower bound: `None` on a first bind before any frame
//!   has been seen (satisfied by any decoded IDR, including 0), or `Some(n)` after seeing/losing up
//!   to `n` (only satisfied by an IDR with `seq > n`). That way a stale request is withdrawn once
//!   the picture recovers and an older ack never hides a newer loss.
//! - Unbinding only deactivates under the registry lock; worker threads are closed and joined on
//!   a reaper after the lock is released, so one slow decoder teardown never stalls other
//!   streams' delivery or signal polling.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;

use rc_session::{WindowEncodedFrame, WindowFrameSink};

/// Frames that may wait per window stream behind the one being decoded (core queue cap = 2).
pub(crate) const STREAM_QUEUE_DEPTH: usize = 2;

/// Outcome of handing one frame to a window decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowDecodeOutcome {
    /// Frame was queued to the codec.
    Decoded,
    /// Decoder needs an IDR before it can continue (reference chain broken or codec reset).
    NeedKeyframe,
    /// Nothing decodable in the packet (e.g. parameter sets only); neither an ack nor a request.
    Skipped,
    /// No surface bound for this stream; frame discarded.
    NoSurface,
}

/// Decoder backend for one window stream; the Android build wraps `AndroidSurfaceDecoder`.
pub(crate) trait WindowStreamDecoder: Send {
    fn decode(&mut self, frame: &WindowEncodedFrame) -> WindowDecodeOutcome;
}

#[derive(Default)]
pub(crate) struct PendingSignals {
    /// Pending IDR requests in insertion order: `(stream_id, after_seq)`.
    /// Missing entry means no pending request; `None` means first bind with no frames seen yet;
    /// `Some(n)` means an IDR must have `frame_seq > n`.
    idr_requests: Vec<(u8, Option<u64>)>,
    idr_decoded: Vec<(u8, u64)>,
}

impl PendingSignals {
    fn purge(&mut self, stream_id: u8) {
        self.idr_requests.retain(|(id, _)| *id != stream_id);
        self.idr_decoded.retain(|(id, _)| *id != stream_id);
    }

    /// Records that `stream_id` needs an IDR. `None` represents a first bind with no frames seen
    /// yet (any decoded IDR satisfies it); `Some(n)` requires an IDR strictly newer than `n`.
    fn request(&mut self, stream_id: u8, after_seq: Option<u64>) {
        if let Some((_, existing)) = self
            .idr_requests
            .iter_mut()
            .find(|(id, _)| *id == stream_id)
        {
            // None (no frame yet) sorts before every observed sequence, including zero.
            *existing = (*existing).max(after_seq);
        } else {
            self.idr_requests.push((stream_id, after_seq));
        }
    }

    /// Records a decoded IDR and withdraws the pending request it supersedes.
    fn ack(&mut self, stream_id: u8, idr_seq: u64) {
        self.idr_decoded.push((stream_id, idr_seq));
        self.idr_requests
            .retain(|(id, bound)| *id != stream_id || bound.is_some_and(|loss| idr_seq <= loss));
    }

    fn drain(&mut self) -> (Vec<u8>, Vec<(u8, u64)>) {
        let requests = self
            .idr_requests
            .drain(..)
            .map(|(stream_id, _)| stream_id)
            .collect();
        let decoded = std::mem::take(&mut self.idr_decoded);
        (requests, decoded)
    }

    #[cfg(test)]
    fn requested_streams(&self) -> Vec<u8> {
        self.idr_requests.iter().map(|(id, _)| *id).collect()
    }
}

pub(crate) struct StreamEntry {
    tx: SyncSender<WindowEncodedFrame>,
    worker: Option<JoinHandle<()>>,
    alive: Arc<AtomicBool>,
    /// Set after a dropped frame; P frames are rejected until an IDR is enqueued.
    awaiting_idr: bool,
    #[cfg(target_os = "android")]
    surface: Arc<crate::ndk_media::WindowSurfaceCell>,
}

impl StreamEntry {
    /// Stops this binding from publishing signals and purges what it already queued. Called
    /// under the registry lock; the worker itself is torn down later by [`teardown`].
    fn deactivate(&self, pending: &Mutex<PendingSignals>, stream_id: u8) {
        let mut p = pending.lock().unwrap_or_else(|e| e.into_inner());
        self.alive.store(false, Ordering::Release);
        p.purge(stream_id);
    }
}

/// Closes retired bindings and joins their workers on a reaper thread. Never called while the
/// registry lock is held, so a slow decoder teardown cannot stall other streams.
fn teardown(retired: Vec<(u8, StreamEntry)>) {
    for (stream_id, entry) in retired {
        let StreamEntry { tx, worker, .. } = entry;
        // If the reaper cannot be spawned, dropping the closure drops `tx`, so the worker still
        // exits on its own and the dropped handle simply detaches it.
        let _ = std::thread::Builder::new()
            .name(format!("rc-win-reap-{stream_id}"))
            .spawn(move || {
                drop(tx);
                if let Some(handle) = worker {
                    let _ = handle.join();
                }
            });
    }
}

type DecoderFactory = dyn Fn(u8, &StreamResources) -> Box<dyn WindowStreamDecoder> + Send + Sync;

/// Per-stream resources handed to the decoder factory.
pub(crate) struct StreamResources {
    #[cfg(target_os = "android")]
    pub surface: Arc<crate::ndk_media::WindowSurfaceCell>,
}

pub(crate) struct Registry {
    pub(crate) streams: HashMap<u8, StreamEntry>,
    pub(crate) pending: Arc<Mutex<PendingSignals>>,
    factory: Arc<DecoderFactory>,
    generation: u64,
    /// Deactivated bindings awaiting [`teardown`] once the registry lock is released.
    retired: Vec<(u8, StreamEntry)>,
    /// Newest frame sequence seen per stream (bound or not), used as the recovery point on bind.
    last_seq: HashMap<u8, u64>,
}

impl Registry {
    pub(crate) fn new(factory: Arc<DecoderFactory>) -> Self {
        Self {
            streams: HashMap::new(),
            pending: Arc::new(Mutex::new(PendingSignals::default())),
            factory,
            generation: 0,
            retired: Vec::new(),
            last_seq: HashMap::new(),
        }
    }

    /// Binds `stream_id` (creating its decoder worker once); frames are only accepted for bound streams.
    pub(crate) fn entry(&mut self, stream_id: u8) -> &mut StreamEntry {
        let pending = Arc::clone(&self.pending);
        let factory = Arc::clone(&self.factory);
        self.streams.entry(stream_id).or_insert_with(|| {
            let resources = StreamResources {
                #[cfg(target_os = "android")]
                surface: Arc::new(crate::ndk_media::WindowSurfaceCell::new()),
            };
            let decoder = factory(stream_id, &resources);
            let (tx, rx) = mpsc::sync_channel(STREAM_QUEUE_DEPTH);
            let alive = Arc::new(AtomicBool::new(true));
            let worker_alive = Arc::clone(&alive);
            let worker = std::thread::Builder::new()
                .name(format!("rc-win-dec-{stream_id}"))
                .spawn(move || run_stream_worker(stream_id, rx, decoder, pending, worker_alive))
                .ok();
            StreamEntry {
                tx,
                worker,
                alive,
                awaiting_idr: false,
                #[cfg(target_os = "android")]
                surface: resources.surface,
            }
        })
    }

    pub(crate) fn deliver(&mut self, frame: WindowEncodedFrame) {
        let stream_id = frame.stream_id;
        if stream_id == 0 {
            return;
        }
        let seq = frame.frame_seq.0;
        let last = self.last_seq.entry(stream_id).or_insert(seq);
        *last = (*last).max(seq);
        let is_idr = frame.is_idr;
        let Some(entry) = self.streams.get_mut(&stream_id) else {
            return;
        };
        if entry.awaiting_idr && !is_idr {
            self.request_idr(stream_id, Some(seq));
            return;
        }
        match entry.tx.try_send(frame) {
            Ok(()) => {
                if is_idr {
                    entry.awaiting_idr = false;
                }
            }
            Err(TrySendError::Full(_)) => {
                entry.awaiting_idr = true;
                self.request_idr(stream_id, Some(seq));
            }
            Err(TrySendError::Disconnected(_)) => {
                // The worker died; drop the binding. A new bind starts over with a fresh IDR request.
                self.release(stream_id);
            }
        }
    }

    fn request_idr(&self, stream_id: u8, after_seq: Option<u64>) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .request(stream_id, after_seq);
    }

    /// Asks for an IDR newer than everything seen so far on `stream_id` (used after (re)binding).
    pub(crate) fn request_fresh_idr(&self, stream_id: u8) {
        self.request_idr(stream_id, self.last_seq.get(&stream_id).copied());
    }

    pub(crate) fn release(&mut self, stream_id: u8) {
        if let Some(e) = self.streams.remove(&stream_id) {
            e.deactivate(&self.pending, stream_id);
            self.retired.push((stream_id, e));
        }
    }

    pub(crate) fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        let ids: Vec<u8> = self.streams.keys().copied().collect();
        for id in ids {
            self.release(id);
        }
        self.last_seq.clear();
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = PendingSignals::default();
    }

    pub(crate) fn drain(&self) -> (Vec<u8>, Vec<(u8, u64)>) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        let mut all = std::mem::take(&mut self.retired);
        for (id, e) in self.streams.drain() {
            e.deactivate(&self.pending, id);
            all.push((id, e));
        }
        teardown(all);
    }
}

/// Requests an IDR for `stream_id` that any later decoded IDR satisfies (test helper).
#[cfg(test)]
pub(crate) fn push_idr_request(pending: &Mutex<PendingSignals>, stream_id: u8) {
    pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .request(stream_id, None);
}

fn run_stream_worker(
    stream_id: u8,
    rx: Receiver<WindowEncodedFrame>,
    mut decoder: Box<dyn WindowStreamDecoder>,
    pending: Arc<Mutex<PendingSignals>>,
    alive: Arc<AtomicBool>,
) {
    while let Ok(frame) = rx.recv() {
        if !alive.load(Ordering::Acquire) {
            break;
        }
        let outcome = decoder.decode(&frame);
        // Check liveness under the signal lock so an unbind (which purges under the same lock)
        // can never be followed by a late publish from this retired binding.
        let mut p = pending.lock().unwrap_or_else(|e| e.into_inner());
        if !alive.load(Ordering::Acquire) {
            break;
        }
        match outcome {
            WindowDecodeOutcome::Decoded if frame.is_idr => p.ack(stream_id, frame.frame_seq.0),
            WindowDecodeOutcome::NeedKeyframe => p.request(stream_id, Some(frame.frame_seq.0)),
            WindowDecodeOutcome::Decoded
            | WindowDecodeOutcome::Skipped
            | WindowDecodeOutcome::NoSurface => {}
        }
    }
}

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();

pub(crate) fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(|| Mutex::new(Registry::new(Arc::new(platform_decoder))))
}

pub(crate) fn with_registry<R>(f: impl FnOnce(&mut Registry) -> R) -> R {
    let (out, retired) = {
        let mut guard = registry().lock().unwrap_or_else(|e| e.into_inner());
        let out = f(&mut guard);
        (out, std::mem::take(&mut guard.retired))
    };
    teardown(retired);
    out
}

/// Sink installed on a controller session via `SessionHandle::set_window_frame_sink`; inert once
/// [`reset`] has run, even if the old session keeps delivering while it shuts down.
pub fn frame_sink() -> WindowFrameSink {
    let generation = with_registry(|r| r.generation);
    Arc::new(move |frame| {
        with_registry(|r| {
            if r.generation == generation {
                r.deliver(frame);
            }
        })
    })
}

/// Stops all window decoders and invalidates every previously issued sink (session closed or replaced).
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
        r.request_fresh_idr(stream_id);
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
                // No payload: the decoder may have dropped into needs-keyframe state.
                Ok(DecodeOutput::Nothing) if dec.needs_keyframe() => {
                    WindowDecodeOutcome::NeedKeyframe
                }
                Ok(DecodeOutput::Nothing) => WindowDecodeOutcome::Skipped,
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
