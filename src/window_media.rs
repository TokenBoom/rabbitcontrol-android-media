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
//! - Decoder workers exist only for streams explicitly bound to a surface ([`attach_window_surface`]);
//!   frames for unbound, reserving, or already-unbound streams are dropped without creating threads
//!   or signals (while still recording `last_seq` for recovery on bind).
//! - Worker creation runs outside the registry lock under a per-stream reservation that coalesces
//!   newer surfaces and releases superseded/failed native references outside all locks. Unbinding
//!   or [`reset`] invalidates in-flight creations so late completions tear down cleanly without
//!   resurrecting a binding or deleting a newer reservation.
//! - Every stream binding owns a liveness flag checked under the signal lock: unbinding purges its
//!   pending IDR requests/acks and a draining worker can no longer publish into a reused ID.
//! - IDR requests track an optional sequence lower bound: `None` on a first bind before any frame
//!   has been seen (satisfied by any decoded IDR, including 0), or `Some(n)` after seeing/losing up
//!   to `n` (only satisfied by an IDR with `seq > n`). That way a stale request is withdrawn once
//!   the picture recovers and an older ack never hides a newer loss.
//! - Successfully enqueued IDRs are tracked per binding (at most 3 in flight: 1 decoding + 2
//!   queued). While a qualifying in-flight IDR can still satisfy a pending request, polling defers
//!   emitting that request up to `rc_session::watchdog::DEFAULT_STALL_US` from the first
//!   qualifying candidate's enqueue time, avoiding redundant IDR requests that truncate P frames.
//! - Unbinding only deactivates under the registry lock; worker threads are closed and joined on
//!   a reaper after the lock is released, so one slow decoder teardown never stalls other
//!   streams' delivery or signal polling.

mod binding;
mod recovery;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;

use rc_session::{WindowEncodedFrame, WindowFrameSink};

pub(crate) use binding::WindowSurface;
use binding::{spawn_worker_thread, PendingReservation, WindowSurfaceSlot, WorkerSpawner};
pub(crate) use recovery::PendingSignals;
use recovery::RecoveryClock;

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

pub(crate) struct StreamEntry {
    tx: SyncSender<WindowEncodedFrame>,
    worker: Option<JoinHandle<()>>,
    alive: Arc<AtomicBool>,
    /// Set after a dropped frame; P frames are rejected until an IDR is enqueued.
    awaiting_idr: bool,
    surface: Arc<WindowSurfaceSlot>,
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
    pub(crate) surface: Arc<WindowSurfaceSlot>,
}

pub(crate) struct Registry {
    pub(crate) streams: HashMap<u8, StreamEntry>,
    reservations: HashMap<u8, PendingReservation>,
    // Order concurrent Surface conversions without holding this lock across JNI.
    next_attach_id: u64,
    last_surface_change: [u64; 256],
    pub(crate) pending: Arc<Mutex<PendingSignals>>,
    factory: Arc<DecoderFactory>,
    spawner: Arc<WorkerSpawner>,
    clock: RecoveryClock,
    generation: u64,
    /// Deactivated bindings awaiting [`teardown`] once the registry lock is released.
    retired: Vec<(u8, StreamEntry)>,
    /// Evicted surface references awaiting drop once the registry lock is released.
    released_surfaces: Vec<WindowSurface>,
    /// Newest frame sequence seen per stream (bound or not), used as the recovery point on bind.
    last_seq: HashMap<u8, u64>,
}

impl Registry {
    pub(crate) fn new(factory: Arc<DecoderFactory>) -> Self {
        Self::with_clock(factory, RecoveryClock::Monotonic)
    }

    fn with_clock(factory: Arc<DecoderFactory>, clock: RecoveryClock) -> Self {
        Self::with_clock_and_spawner(factory, clock, Arc::new(spawn_worker_thread))
    }

    fn with_clock_and_spawner(
        factory: Arc<DecoderFactory>,
        clock: RecoveryClock,
        spawner: Arc<WorkerSpawner>,
    ) -> Self {
        Self {
            streams: HashMap::new(),
            reservations: HashMap::new(),
            next_attach_id: 0,
            last_surface_change: [0; 256],
            pending: Arc::new(Mutex::new(PendingSignals::default())),
            factory,
            spawner,
            clock,
            generation: 0,
            retired: Vec::new(),
            released_surfaces: Vec::new(),
            last_seq: HashMap::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_spawner(factory: Arc<DecoderFactory>, spawner: Arc<WorkerSpawner>) -> Self {
        Self::with_clock_and_spawner(factory, RecoveryClock::Monotonic, spawner)
    }

    #[cfg(test)]
    pub(crate) fn try_entry(&mut self, stream_id: u8) -> std::io::Result<&mut StreamEntry> {
        if !self.streams.contains_key(&stream_id) {
            let entry = binding::prepare_stream_entry(
                stream_id,
                &self.factory,
                &self.spawner,
                Arc::clone(&self.pending),
            )?;
            self.streams.insert(stream_id, entry);
        }
        Ok(self
            .streams
            .get_mut(&stream_id)
            .expect("stream entry just inserted"))
    }

    /// Binds `stream_id` (creating its decoder worker once); frames are only accepted for bound streams.
    #[cfg(test)]
    pub(crate) fn entry(&mut self, stream_id: u8) -> &mut StreamEntry {
        self.try_entry(stream_id)
            .expect("window decoder worker spawn failed in test")
    }

    pub(crate) fn deliver(&mut self, frame: WindowEncodedFrame) {
        let stream_id = frame.stream_id;
        if stream_id == 0 {
            return;
        }
        let seq = frame.frame_seq.0;
        let last = self.last_seq.entry(stream_id).or_insert(seq);
        *last = (*last).max(seq);
        let Some(entry) = self.streams.get_mut(&stream_id) else {
            return;
        };
        let is_idr = frame.is_idr;
        if entry.awaiting_idr && !is_idr {
            self.request_idr(stream_id, Some(seq));
            return;
        }
        // Publish successful IDR admission before the worker can publish completion.
        // Release the signal lock before processing either error (both can reacquire it).
        let sent = if is_idr {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            let result = entry.tx.try_send(frame);
            if result.is_ok() {
                pending.note_idr_enqueued(stream_id, seq, self.clock.now());
            }
            result
        } else {
            entry.tx.try_send(frame)
        };
        match sent {
            Ok(()) => {
                if is_idr {
                    entry.awaiting_idr = false;
                }
            }
            Err(TrySendError::Full(_)) => {
                entry.awaiting_idr = true;
                self.request_idr(stream_id, Some(seq));
            }
            Err(TrySendError::Disconnected(_)) => self.retire_worker(stream_id),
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

    fn take_reservation(
        &mut self,
        stream_id: u8,
        generation: u64,
        id: u64,
    ) -> Option<WindowSurface> {
        if self.generation != generation || self.reservations.get(&stream_id)?.id != id {
            return None;
        }
        self.reservations.remove(&stream_id).map(|res| res.surface)
    }

    pub(crate) fn release(&mut self, stream_id: u8) {
        // Invalidate even conversions which haven't returned a native reference yet.
        self.last_surface_change[usize::from(stream_id)] = self.next_attach_id;
        if let Some(res) = self.reservations.remove(&stream_id) {
            self.released_surfaces.push(res.surface);
        }
        self.retire_worker(stream_id);
    }

    // A dead decoder invalidates only its own binding. An explicit replacement
    // Surface may still be converting outside the registry lock.
    fn retire_worker(&mut self, stream_id: u8) {
        if let Some(e) = self.streams.remove(&stream_id) {
            e.deactivate(&self.pending, stream_id);
            if let Some(surface) = e.surface.replace(None) {
                self.released_surfaces.push(surface);
            }
            self.retired.push((stream_id, e));
        }
    }

    pub(crate) fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.next_attach_id = 0;
        self.last_surface_change.fill(0);
        self.released_surfaces
            .extend(self.reservations.drain().map(|(_, res)| res.surface));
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
            .drain_with_clock(&self.clock)
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        let mut surfaces = std::mem::take(&mut self.released_surfaces);
        surfaces.extend(self.reservations.drain().map(|(_, res)| res.surface));
        let mut all = std::mem::take(&mut self.retired);
        for (id, e) in self.streams.drain() {
            e.deactivate(&self.pending, id);
            if let Some(surface) = e.surface.replace(None) {
                surfaces.push(surface);
            }
            all.push((id, e));
        }
        drop(surfaces);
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
        // Normal P frames without a keyframe failure hold no in-flight IDR candidate and emit no
        // signal, so avoid taking the signal lock on the hot path.
        if !frame.is_idr && !matches!(outcome, WindowDecodeOutcome::NeedKeyframe) {
            continue;
        }
        // Check liveness under the signal lock so an unbind (which purges under the same lock)
        // can never be followed by a late publish or candidate removal from this retired binding.
        let mut p = pending.lock().unwrap_or_else(|e| e.into_inner());
        if !alive.load(Ordering::Acquire) {
            break;
        }
        if frame.is_idr {
            p.finish_idr(stream_id, frame.frame_seq.0, outcome);
        } else {
            p.request(stream_id, Some(frame.frame_seq.0));
        }
    }
}

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();

pub(crate) fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(|| Mutex::new(Registry::new(Arc::new(platform_decoder))))
}

pub(crate) fn with_locked_registry<R>(
    reg: &Mutex<Registry>,
    f: impl FnOnce(&mut Registry) -> R,
) -> R {
    let (out, retired, surfaces) = {
        let mut guard = reg.lock().unwrap_or_else(|e| e.into_inner());
        let out = f(&mut guard);
        (
            out,
            std::mem::take(&mut guard.retired),
            std::mem::take(&mut guard.released_surfaces),
        )
    };
    drop(surfaces);
    teardown(retired);
    out
}

pub(crate) fn with_registry<R>(f: impl FnOnce(&mut Registry) -> R) -> R {
    with_locked_registry(registry(), f)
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

/// Reset runs under the session write lock. Move the actual native releases and
/// reaper starts to the caller, after both locks have been released.
pub(crate) struct RetiredBindings {
    entries: Vec<(u8, StreamEntry)>,
    surfaces: Vec<WindowSurface>,
}

impl Drop for RetiredBindings {
    fn drop(&mut self) {
        self.surfaces.clear();
        teardown(std::mem::take(&mut self.entries));
    }
}

/// Invalidate old sinks and detach bindings atomically with session replacement.
pub(crate) fn reset() -> RetiredBindings {
    let mut r = registry().lock().unwrap_or_else(|e| e.into_inner());
    r.reset();
    RetiredBindings {
        entries: std::mem::take(&mut r.retired),
        surfaces: std::mem::take(&mut r.released_surfaces),
    }
}

/// Returns `(streams needing an IDR, decoded IDRs as (stream_id, frame_seq))` since the last call.
pub fn drain_signals() -> (Vec<u8>, Vec<(u8, u64)>) {
    with_registry(|r| r.drain())
}

/// Dispatches a `Core.attachWindowSurface` call through the shared bind/unbind path:
/// - invalid/zero stream IDs are ignored without touching the surface or registry;
/// - an explicit null surface unbinds and invalidates any in-flight creation;
/// - a non-null surface that fails to convert keeps any existing binding intact;
/// - a valid surface binds (preparing workers outside locks and coalescing concurrent attaches).
pub(crate) fn attach_window_surface<FConvert>(
    stream_id: i32,
    surface_is_null: bool,
    convert_surface: FConvert,
) where
    FConvert: FnOnce() -> Option<WindowSurface>,
{
    let _ = binding::dispatch_window_surface_attach(
        registry(),
        stream_id,
        surface_is_null,
        convert_surface,
    );
}

#[cfg(target_os = "android")]
fn platform_decoder(_stream_id: u8, res: &StreamResources) -> Box<dyn WindowStreamDecoder> {
    Box::new(android::AndroidWindowDecoder::new(
        res.surface.native_cell(),
    ))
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
