//! Window decoder worker preparation outside the registry lock, per-stream binding reservations with latest-surface
//! coalescing, single-owner surface handoff/release, and throttled spawn-failure diagnostics.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Instant;

use super::{
    with_locked_registry, DecoderFactory, PendingSignals, Registry, StreamEntry, StreamResources,
    STREAM_QUEUE_DEPTH,
};

pub(super) type WorkerTask = Box<dyn FnOnce() + Send + 'static>;
pub(super) type WorkerSpawner =
    dyn Fn(String, WorkerTask) -> io::Result<JoinHandle<()>> + Send + Sync;

/// Spawns one dedicated window decoder thread without swallowing OS thread-creation errors.
pub(super) fn spawn_worker_thread(name: String, task: WorkerTask) -> io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name(name).spawn(task)
}

/// Owned, single-owner window output surface handle passed through the shared bind path.
pub(crate) enum WindowSurface {
    #[cfg(target_os = "android")]
    Native(crate::ndk_media::AcquiredWindow),
    #[cfg(test)]
    Tracked(TrackedSurface),
    #[cfg(all(not(target_os = "android"), not(test)))]
    _HostUnused(std::convert::Infallible),
}

#[cfg(test)]
#[derive(Default)]
struct TrackedSurfaceState {
    surface: Option<TrackedSurface>,
    generation: u64,
}

/// Shared surface slot owned by one stream binding and read by its decoder worker.
/// Replacing a surface swaps under the slot lock and returns the previous reference for out-of-lock
/// release.
pub(crate) struct WindowSurfaceSlot {
    #[cfg(target_os = "android")]
    native: Arc<crate::ndk_media::WindowSurfaceCell>,
    #[cfg(test)]
    tracked: Mutex<TrackedSurfaceState>,
}

impl WindowSurfaceSlot {
    pub(crate) fn new() -> Self {
        Self {
            #[cfg(target_os = "android")]
            native: Arc::new(crate::ndk_media::WindowSurfaceCell::new()),
            #[cfg(test)]
            tracked: Mutex::new(TrackedSurfaceState::default()),
        }
    }

    #[cfg(target_os = "android")]
    pub(crate) fn native_cell(&self) -> Arc<crate::ndk_media::WindowSurfaceCell> {
        Arc::clone(&self.native)
    }

    /// Replaces the bound surface (`None` clears) while holding the slot lock only for the swap
    /// and generation bump; returns the previous reference to be dropped outside all locks.
    #[must_use]
    pub(crate) fn replace(&self, next: Option<WindowSurface>) -> Option<WindowSurface> {
        match next {
            #[cfg(target_os = "android")]
            Some(WindowSurface::Native(win)) => {
                self.native.replace(Some(win)).map(WindowSurface::Native)
            }
            #[cfg(test)]
            Some(WindowSurface::Tracked(surface)) => {
                let prev = {
                    let mut st = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
                    st.generation = st.generation.wrapping_add(1);
                    st.surface.replace(surface)
                };
                prev.map(WindowSurface::Tracked)
            }
            #[cfg(all(not(target_os = "android"), not(test)))]
            Some(WindowSurface::_HostUnused(never)) => match never {},
            None => self.clear(),
        }
    }

    fn clear(&self) -> Option<WindowSurface> {
        #[cfg(target_os = "android")]
        let native_prev = self.native.replace(None).map(WindowSurface::Native);
        #[cfg(test)]
        let tracked_prev = {
            let mut st = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
            st.generation = st.generation.wrapping_add(1);
            st.surface.take()
        }
        .map(WindowSurface::Tracked);

        #[cfg(all(target_os = "android", test))]
        {
            native_prev.or(tracked_prev)
        }
        #[cfg(all(target_os = "android", not(test)))]
        {
            native_prev
        }
        #[cfg(all(not(target_os = "android"), test))]
        {
            tracked_prev
        }
        #[cfg(all(not(target_os = "android"), not(test)))]
        {
            None
        }
    }

    #[cfg(test)]
    pub(crate) fn current_tracked(&self) -> Option<(u64, u64)> {
        let st = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
        st.surface.as_ref().map(|s| (s.id, st.generation))
    }

    #[cfg(test)]
    pub(crate) fn try_lock_available(&self) -> bool {
        self.tracked.try_lock().is_ok()
    }
}

/// In-flight binding reservation for a stream whose decoder worker is being created outside locks.
/// At most one reservation (and at most one pending surface reference) exists per stream.
pub(super) struct PendingReservation {
    pub(super) id: u64,
    pub(super) surface: WindowSurface,
}

/// Internal result of attempting to bind a non-null surface to a valid window stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttachOutcome {
    /// Bound the surface onto an active stream or completed creating a new binding.
    Bound,
    /// Replaced the pending surface inside an already in-flight creation for the same stream.
    CoalescedIntoPending,
    /// Spawning the decoder worker failed; the reservation was removed and its surface released.
    SpawnFailed,
    /// The reservation or session generation was invalidated by unbind/reset before publication.
    Invalidated,
}

/// Result of dispatching a JNI `attachWindowSurface` call through the shared binding path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowSurfaceAttachDispatch {
    IgnoredInvalidStream,
    Detached,
    ConvertFailedKeptExisting,
    Attached(AttachOutcome),
}

enum BeginAttach {
    Done(AttachOutcome),
    StartCreate {
        factory: Arc<DecoderFactory>,
        spawner: Arc<WorkerSpawner>,
        pending: Arc<Mutex<PendingSignals>>,
    },
}

struct ReservationGuard<'a> {
    registry: &'a Mutex<Registry>,
    stream_id: u8,
    generation: u64,
    reservation_id: u64,
    armed: bool,
}

impl Drop for ReservationGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        with_locked_registry(self.registry, |r| {
            if let Some(surface) =
                r.take_reservation(self.stream_id, self.generation, self.reservation_id)
            {
                r.released_surfaces.push(surface);
            }
        });
    }
}

/// Builds a stream's surface slot, decoder, bounded channel, and worker thread outside locks.
pub(super) fn prepare_stream_entry(
    stream_id: u8,
    factory: &Arc<DecoderFactory>,
    spawner: &Arc<WorkerSpawner>,
    pending: Arc<Mutex<PendingSignals>>,
) -> io::Result<StreamEntry> {
    let surface = Arc::new(WindowSurfaceSlot::new());
    let resources = StreamResources {
        surface: Arc::clone(&surface),
    };
    let decoder = factory(stream_id, &resources);
    let (tx, rx) = mpsc::sync_channel(STREAM_QUEUE_DEPTH);
    let alive = Arc::new(AtomicBool::new(true));
    let worker_alive = Arc::clone(&alive);
    let worker = spawner(
        format!("rc-win-dec-{stream_id}"),
        Box::new(move || super::run_stream_worker(stream_id, rx, decoder, pending, worker_alive)),
    )?;
    Ok(StreamEntry {
        tx,
        worker: Some(worker),
        alive,
        awaiting_idr: false,
        surface,
    })
}

#[cfg(test)]
pub(super) fn attach_window_in(
    registry: &Mutex<Registry>,
    stream_id: u8,
    surface: WindowSurface,
) -> AttachOutcome {
    match dispatch_window_surface_attach(registry, stream_id.into(), false, || Some(surface)) {
        WindowSurfaceAttachDispatch::Attached(outcome) => outcome,
        _ => AttachOutcome::Invalidated,
    }
}

/// Reserve under the registry lock, prepare resources outside it, then publish
/// only if this creation still owns the stream.
fn bind_converted(
    registry: &Mutex<Registry>,
    stream_id: u8,
    generation: u64,
    reservation_id: u64,
    surface: WindowSurface,
) -> AttachOutcome {
    let begin = with_locked_registry(registry, |r| {
        let last = &mut r.last_surface_change[usize::from(stream_id)];
        if generation != r.generation || reservation_id <= *last {
            r.released_surfaces.push(surface);
            return BeginAttach::Done(AttachOutcome::Invalidated);
        }
        *last = reservation_id;
        // The worker can exit before another frame discovers the disconnected
        // receiver. Only an explicit bind may replace it, never a delivery retry.
        if r.streams
            .get(&stream_id)
            .is_some_and(|entry| entry.worker.as_ref().is_none_or(JoinHandle::is_finished))
        {
            r.retire_worker(stream_id);
        }
        if let Some(entry) = r.streams.get(&stream_id) {
            if let Some(prev) = entry.surface.replace(Some(surface)) {
                r.released_surfaces.push(prev);
            }
            r.request_fresh_idr(stream_id);
            return BeginAttach::Done(AttachOutcome::Bound);
        }
        if let Some(res) = r.reservations.get_mut(&stream_id) {
            r.released_surfaces
                .push(std::mem::replace(&mut res.surface, surface));
            return BeginAttach::Done(AttachOutcome::CoalescedIntoPending);
        }
        r.reservations.insert(
            stream_id,
            PendingReservation {
                id: reservation_id,
                surface,
            },
        );
        BeginAttach::StartCreate {
            factory: Arc::clone(&r.factory),
            spawner: Arc::clone(&r.spawner),
            pending: Arc::clone(&r.pending),
        }
    });
    let (factory, spawner, pending) = match begin {
        BeginAttach::Done(result) => return result,
        BeginAttach::StartCreate {
            factory,
            spawner,
            pending,
        } => (factory, spawner, pending),
    };

    let mut guard = ReservationGuard {
        registry,
        stream_id,
        generation,
        reservation_id,
        armed: true,
    };
    let prepared = prepare_stream_entry(stream_id, &factory, &spawner, pending);
    let outcome = with_locked_registry(registry, |r| {
        let current = r.take_reservation(stream_id, generation, reservation_id);
        guard.armed = false;
        match (current, prepared) {
            (Some(latest), Ok(candidate)) => {
                if let Some(old) = candidate.surface.replace(Some(latest)) {
                    r.released_surfaces.push(old);
                }
                debug_assert!(!r.streams.contains_key(&stream_id));
                r.streams.insert(stream_id, candidate);
                r.request_fresh_idr(stream_id);
                AttachOutcome::Bound
            }
            (Some(latest), Err(_)) => {
                r.released_surfaces.push(latest);
                AttachOutcome::SpawnFailed
            }
            (None, result) => {
                // This worker was never published. Purging here would erase a newer binding's signals.
                if let Ok(stale) = result {
                    stale.alive.store(false, Ordering::Release);
                    r.retired.push((stream_id, stale));
                }
                AttachOutcome::Invalidated
            }
        }
    });
    if outcome == AttachOutcome::SpawnFailed {
        log_spawn_failure_throttled(stream_id);
    }
    outcome
}

/// Unbinds `stream_id`, invalidating both any active binding and any in-flight reservation.
pub(crate) fn detach_window_in(registry: &Mutex<Registry>, stream_id: u8) {
    if stream_id == 0 {
        return;
    }
    with_locked_registry(registry, |r| r.release(stream_id));
}

/// Shared JNI `attachWindowSurface` dispatch logic:
/// - rejects invalid/zero stream IDs without touching the surface or registry;
/// - unbinds only on an explicit null Surface;
/// - keeps any existing binding untouched when a non-null Surface fails to convert.
pub(crate) fn dispatch_window_surface_attach<FConvert>(
    registry: &Mutex<Registry>,
    stream_id: i32,
    surface_is_null: bool,
    convert_surface: FConvert,
) -> WindowSurfaceAttachDispatch
where
    FConvert: FnOnce() -> Option<WindowSurface>,
{
    let Ok(sid) = u8::try_from(stream_id) else {
        return WindowSurfaceAttachDispatch::IgnoredInvalidStream;
    };
    if sid == 0 {
        return WindowSurfaceAttachDispatch::IgnoredInvalidStream;
    }
    if surface_is_null {
        detach_window_in(registry, sid);
        return WindowSurfaceAttachDispatch::Detached;
    }
    // A blocked ANativeWindow_fromSurface may return after a detach, reset or newer bind.
    // Failed conversions leave the previous valid surface (including a reservation) untouched.
    let (generation, id) = with_locked_registry(registry, |r| {
        r.next_attach_id += 1;
        (r.generation, r.next_attach_id)
    });
    let Some(surface) = convert_surface() else {
        log_surface_convert_failure_throttled(sid);
        return WindowSurfaceAttachDispatch::ConvertFailedKeptExisting;
    };
    WindowSurfaceAttachDispatch::Attached(bind_converted(registry, sid, generation, id, surface))
}

pub(super) const WINDOW_MEDIA_LOG_COOLDOWN_MS: u64 = 500;
pub(super) const LOG_THROTTLE_UNSET: u64 = u64::MAX;

static LOG_CLOCK_ORIGIN: OnceLock<Instant> = OnceLock::new();
static SPAWN_FAIL_THROTTLE: AtomicU64 = AtomicU64::new(LOG_THROTTLE_UNSET);
static CONVERT_FAIL_THROTTLE: AtomicU64 = AtomicU64::new(LOG_THROTTLE_UNSET);

pub(super) fn format_spawn_failure_event(stream_id: u8) -> String {
    format!(
        "window_media event=worker_spawn_failed stream_id={stream_id} reason=thread_spawn_failed"
    )
}

fn format_surface_convert_failure_event(stream_id: u8) -> String {
    format!(
        "window_media event=surface_convert_failed stream_id={stream_id} reason=native_window_null"
    )
}

pub(super) fn try_emit_throttled_with<F, S>(
    enabled: bool,
    slot: &AtomicU64,
    now_ms: u64,
    msg_fn: F,
    sink: S,
) -> bool
where
    F: FnOnce() -> String,
    S: FnOnce(&str),
{
    if !enabled {
        return false;
    }
    let clamped = now_ms.min(LOG_THROTTLE_UNSET - 1);
    loop {
        let prev = slot.load(Ordering::Acquire);
        let allow = prev == LOG_THROTTLE_UNSET
            || clamped.saturating_sub(prev) >= WINDOW_MEDIA_LOG_COOLDOWN_MS;
        if !allow {
            return false;
        }
        if slot
            .compare_exchange(prev, clamped, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let msg = msg_fn();
            sink(&msg);
            return true;
        }
    }
}

fn log_uptime_ms() -> u64 {
    let origin = LOG_CLOCK_ORIGIN.get_or_init(Instant::now);
    u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn log_spawn_failure_throttled(stream_id: u8) {
    if !rc_client_core::debug_log::is_debug_log_enabled() {
        return;
    }
    let now_ms = log_uptime_ms();
    let _ = try_emit_throttled_with(
        true,
        &SPAWN_FAIL_THROTTLE,
        now_ms,
        || format_spawn_failure_event(stream_id),
        rc_client_core::debug_log::log_client_event,
    );
}

fn log_surface_convert_failure_throttled(stream_id: u8) {
    if !rc_client_core::debug_log::is_debug_log_enabled() {
        return;
    }
    let now_ms = log_uptime_ms();
    let _ = try_emit_throttled_with(
        true,
        &CONVERT_FAIL_THROTTLE,
        now_ms,
        || format_surface_convert_failure_event(stream_id),
        rc_client_core::debug_log::log_client_event,
    );
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct SurfaceTracker {
    acquired: std::sync::atomic::AtomicUsize,
    released: std::sync::atomic::AtomicUsize,
    released_ids: Mutex<Vec<u64>>,
}

#[cfg(test)]
impl SurfaceTracker {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn acquire_with_drop_hook(
        self: &Arc<Self>,
        id: u64,
        on_drop: impl FnOnce(u64) + Send + 'static,
    ) -> TrackedSurface {
        self.acquired.fetch_add(1, Ordering::AcqRel);
        TrackedSurface {
            id,
            tracker: Arc::clone(self),
            on_drop: Some(Box::new(on_drop)),
        }
    }

    pub(crate) fn acquired(&self) -> usize {
        self.acquired.load(Ordering::Acquire)
    }

    pub(crate) fn released(&self) -> usize {
        self.released.load(Ordering::Acquire)
    }

    pub(crate) fn released_ids(&self) -> Vec<u64> {
        self.released_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[cfg(test)]
pub(crate) struct TrackedSurface {
    pub(crate) id: u64,
    tracker: Arc<SurfaceTracker>,
    on_drop: Option<Box<dyn FnOnce(u64) + Send>>,
}

#[cfg(test)]
impl Drop for TrackedSurface {
    fn drop(&mut self) {
        self.tracker.released.fetch_add(1, Ordering::AcqRel);
        self.tracker
            .released_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(self.id);
        if let Some(on_drop) = self.on_drop.take() {
            on_drop(self.id);
        }
    }
}
