//! Leaf-locked `ANativeWindow` surface handoff slot, lock-free atomic encoder control,
//! IDR cooldown throttler, and host encoder diagnostics.
//!
//! Lock hierarchy invariant:
//! - `NATIVE_HOST_SURFACE` and `HOST_ENCODER_DIAG_META` are strict leaf locks.
//! - Neither lock EVER calls into `FRAME_QUEUE`, `ENCODER_CMDS`, `CODEC_CANDIDATES`,
//!   `ANativeWindow_toSurface`, or `ANativeWindow_release`.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rc_encode::Codec;
use serde::Serialize;

/// Minimum interval between consecutive hardware `request-sync` parameter updates.
pub const NATIVE_IDR_COOLDOWN: Duration = Duration::from_millis(350);

static NATIVE_HOST_ENCODER_ENABLED: AtomicBool = AtomicBool::new(false);
static NEXT_SURFACE_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Returns whether this build target supports the Android NDK `AMediaCodec_createInputSurface`
/// host encoder path.
#[inline]
pub const fn is_native_host_encoder_supported() -> bool {
    cfg!(target_os = "android")
}

/// Opts in (or out) of the Android NDK `AMediaCodec_createInputSurface` host encoder.
///
/// Defaults to `false` for 100% backward compatibility with legacy APKs. On non-Android targets
/// enabling returns `false` and leaves the flag disabled.
pub fn set_native_host_encoder_enabled(enabled: bool) -> bool {
    let effective = enabled && is_native_host_encoder_supported();
    NATIVE_HOST_ENCODER_ENABLED.store(effective, Ordering::Release);
    effective
}

/// Returns whether native NDK host surface encoding is currently opted in.
#[inline]
pub fn is_native_host_encoder_enabled() -> bool {
    NATIVE_HOST_ENCODER_ENABLED.load(Ordering::Acquire)
}

/// RAII wrapper around an acquired `ANativeWindow*` reference.
///
/// On Android, dropping releases the owned `ANativeWindow` refcount via `ANativeWindow_release`.
/// Always drop outside `NATIVE_HOST_SURFACE` to preserve leaf-lock discipline.
pub struct AcquiredWindow {
    #[cfg(target_os = "android")]
    ptr: *mut crate::ndk_media::sys::ANativeWindow,
    #[cfg(not(target_os = "android"))]
    token: usize,
}

#[cfg(target_os = "android")]
unsafe impl Send for AcquiredWindow {}

impl AcquiredWindow {
    /// Wraps an already-acquired `ANativeWindow*` (e.g., returned by
    /// `AMediaCodec_createInputSurface` or `ANativeWindow_acquire`).
    #[cfg(target_os = "android")]
    pub unsafe fn from_owned_raw(ptr: *mut crate::ndk_media::sys::ANativeWindow) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            Some(Self { ptr })
        }
    }

    #[cfg(target_os = "android")]
    pub fn as_ptr(&self) -> *mut crate::ndk_media::sys::ANativeWindow {
        self.ptr
    }

    #[cfg(not(target_os = "android"))]
    pub fn from_test_token(token: usize) -> Option<Self> {
        (token != 0).then_some(Self { token })
    }

    #[cfg(not(target_os = "android"))]
    pub fn test_token(&self) -> usize {
        self.token
    }
}

impl Drop for AcquiredWindow {
    fn drop(&mut self) {
        #[cfg(target_os = "android")]
        if !self.ptr.is_null() {
            unsafe {
                crate::ndk_media::sys::ANativeWindow_release(self.ptr);
            }
            self.ptr = std::ptr::null_mut();
        }
    }
}

/// Lock-free control block shared between `AndroidNdkHostEncoder`, `NATIVE_HOST_SURFACE`,
/// and the dedicated `rc-host-ndk-enc` worker thread.
pub struct NdkEncoderControl {
    stop: AtomicBool,
    failed: AtomicBool,
    pending_bitrate_bps: AtomicU32,
    pending_idr: AtomicBool,
}

impl Default for NdkEncoderControl {
    fn default() -> Self {
        Self::new()
    }
}

impl NdkEncoderControl {
    pub fn new() -> Self {
        Self {
            stop: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            pending_bitrate_bps: AtomicU32::new(0),
            pending_idr: AtomicBool::new(false),
        }
    }

    #[inline]
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    #[inline]
    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Marks the encoder as fatally failed (Release) BEFORE signaling `FRAME_QUEUE`, preventing
    /// any lost-failure window between `create_encoder` and `AndroidCaptureBackend::new_at`.
    #[inline]
    pub fn mark_failed(&self) {
        self.failed.store(true, Ordering::Release);
    }

    #[inline]
    pub fn is_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    #[inline]
    pub fn set_bitrate(&self, bps: u32) {
        if bps > 0 {
            self.pending_bitrate_bps.store(bps, Ordering::Release);
        }
    }

    #[inline]
    pub fn take_pending_bitrate(&self) -> Option<u32> {
        let bps = self.pending_bitrate_bps.swap(0, Ordering::AcqRel);
        (bps > 0).then_some(bps)
    }

    #[inline]
    pub fn request_idr(&self) {
        self.pending_idr.store(true, Ordering::Release);
    }

    #[inline]
    pub fn take_pending_idr(&self) -> bool {
        self.pending_idr.swap(false, Ordering::AcqRel)
    }
}

/// Single-thread IDR cooldown throttler owned by `rc-host-ndk-enc`.
///
/// Guarantees:
/// - At most one `request-sync` parameter call per [`NATIVE_IDR_COOLDOWN`] (350ms).
/// - Requests arriving during cooldown are never dropped: they latch `deferred = true`
///   and fire automatically once cooldown expires on the next output or idle tick.
/// - Keyframe arrival cancels stale deferred requests (`deferred_at <= now`) without
///   erasing any newer request.
#[derive(Debug, Default)]
pub struct IdrThrottleState {
    last_sent_at: Option<Instant>,
    deferred: bool,
    deferred_at: Option<Instant>,
}

impl IdrThrottleState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests a keyframe at `now`. Returns `true` if the encoder should issue
    /// `request-sync` immediately, or `false` if deferred until cooldown elapses.
    pub fn request(&mut self, now: Instant) -> bool {
        if self
            .last_sent_at
            .is_some_and(|prev| now.saturating_duration_since(prev) < NATIVE_IDR_COOLDOWN)
        {
            self.deferred = true;
            self.deferred_at = Some(now);
            return false;
        }
        self.deferred = false;
        self.deferred_at = None;
        self.last_sent_at = Some(now);
        true
    }

    /// Flushes a deferred IDR once cooldown has elapsed. Returns `true` if `request-sync`
    /// should be issued now.
    pub fn flush_deferred(&mut self, now: Instant) -> bool {
        if !self.deferred {
            return false;
        }
        if self
            .last_sent_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= NATIVE_IDR_COOLDOWN)
        {
            self.deferred = false;
            self.deferred_at = None;
            self.last_sent_at = Some(now);
            return true;
        }
        false
    }

    /// Clears a pending deferred IDR satisfied by a keyframe produced at `now`.
    pub fn on_keyframe_emitted(&mut self, now: Instant) {
        if self.deferred && self.deferred_at.is_none_or(|t| t <= now) {
            self.deferred = false;
            self.deferred_at = None;
        }
    }
}

/// Handshake descriptor created by `create_encoder` and claimed once by `create_capture`.
#[derive(Clone)]
pub struct PendingNativeAttach {
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub codec: Codec,
    pub control: Arc<NdkEncoderControl>,
}

#[derive(Default)]
struct NativeSurfaceSlot {
    generation: u64,
    window: Option<AcquiredWindow>,
    pending_attach: Option<PendingNativeAttach>,
    claimed: bool,
    detached_emitted: bool,
    active_control: Option<Arc<NdkEncoderControl>>,
}

static NATIVE_HOST_SURFACE: OnceLock<Mutex<NativeSurfaceSlot>> = OnceLock::new();

fn native_host_surface() -> &'static Mutex<NativeSurfaceSlot> {
    NATIVE_HOST_SURFACE.get_or_init(|| Mutex::new(NativeSurfaceSlot::default()))
}

/// Allocates the next monotonic surface generation id (always >= 1).
pub fn allocate_surface_generation() -> u64 {
    NEXT_SURFACE_GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// Publishes a newly created NDK input surface into the leaf-locked handoff slot.
///
/// Any superseded `ANativeWindow` is dropped strictly outside the mutex.
pub fn publish_native_surface(
    generation: u64,
    window: AcquiredWindow,
    width: u32,
    height: u32,
    codec: Codec,
    control: Arc<NdkEncoderControl>,
) {
    let prev_window = {
        let mut slot = native_host_surface()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev = slot.window.replace(window);
        slot.generation = generation;
        slot.pending_attach = Some(PendingNativeAttach {
            generation,
            width,
            height,
            codec,
            control: Arc::clone(&control),
        });
        slot.claimed = false;
        slot.detached_emitted = false;
        slot.active_control = Some(control);
        prev
    };
    drop(prev_window);
}

/// Atomically claims an unclaimed native encoder surface matching `codec` during
/// `AndroidCaptureBackend::new_at`.
pub fn claim_pending_native_attach(codec: Codec) -> Option<PendingNativeAttach> {
    let mut slot = native_host_surface()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let matches = slot
        .pending_attach
        .as_ref()
        .is_some_and(|p| p.codec == codec);
    if !matches {
        return None;
    }
    let attach = slot.pending_attach.take()?;
    slot.claimed = true;
    Some(attach)
}

/// Idempotently marks `generation` as detached (used by `AndroidCaptureBackend::drop`).
///
/// Returns `true` iff `DetachSurface { surface_generation: generation }` must be emitted now.
pub fn mark_surface_detached(generation: u64) -> bool {
    let mut slot = native_host_surface()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if slot.generation == generation && slot.claimed && !slot.detached_emitted {
        slot.detached_emitted = true;
        true
    } else {
        false
    }
}

/// Atomically removes the surface slot for `generation` (used by `AndroidNdkHostEncoder::drop`
/// BEFORE joining the worker thread so no new `acquireHostInputSurface(gen)` can race teardown).
///
/// Returns `(owned_window, should_emit_detach)`. The caller MUST drop `owned_window` outside all
/// locks (and after joining the worker thread so the codec finishes `stop`/`delete` first).
pub fn take_native_surface_for_generation(generation: u64) -> (Option<AcquiredWindow>, bool) {
    let mut slot = native_host_surface()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if slot.generation != generation {
        return (None, false);
    }
    let should_emit_detach = slot.claimed && !slot.detached_emitted;
    let win = slot.window.take();
    slot.pending_attach = None;
    slot.claimed = false;
    slot.detached_emitted = true;
    slot.active_control = None;
    (win, should_emit_detach)
}

/// Clears any lingering native surface slot (called from `stop_host` / test reset).
/// Releases any owned `ANativeWindow` strictly outside the mutex.
pub fn clear_all_native_surface() {
    let prev = {
        let mut slot = native_host_surface()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let win = slot.window.take();
        slot.pending_attach = None;
        slot.claimed = false;
        slot.detached_emitted = true;
        slot.active_control = None;
        win
    };
    drop(prev);
}

/// Requests an IDR directly on the active native encoder via its lock-free `NdkEncoderControl`.
///
/// Returns `true` if a matching active native encoder control block was signaled.
pub fn request_active_native_idr(expected_generation: Option<u64>) -> bool {
    let ctrl = {
        let slot = native_host_surface()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let gen_ok = expected_generation.is_none_or(|g| slot.generation == g);
        if gen_ok {
            slot.active_control.clone()
        } else {
            None
        }
    };
    if let Some(c) = ctrl {
        c.request_idr();
        true
    } else {
        false
    }
}

/// Acquires a temporary reference to the active `ANativeWindow` for `expected_generation` (> 0),
/// drops the leaf mutex, converts it to a Java `android.view.Surface` via `ANativeWindow_toSurface`,
/// and immediately releases the temporary native reference via RAII (`AcquiredWindow::drop`).
#[cfg(target_os = "android")]
pub fn acquire_host_input_surface(
    env: &mut jni::JNIEnv,
    expected_generation: i64,
) -> jni::sys::jobject {
    if expected_generation <= 0 {
        return std::ptr::null_mut();
    }
    let target_gen = expected_generation as u64;
    let temp_window: Option<AcquiredWindow> = {
        let slot = native_host_surface()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if slot.generation != target_gen {
            None
        } else if let Some(w) = slot.window.as_ref() {
            let raw = w.as_ptr();
            unsafe {
                crate::ndk_media::sys::ANativeWindow_acquire(raw);
                AcquiredWindow::from_owned_raw(raw)
            }
        } else {
            None
        }
    };
    let Some(guard) = temp_window else {
        return std::ptr::null_mut();
    };
    // `ANativeWindow_toSurface` acquires its own ref for the returned Java Surface.
    // Dropping `guard` immediately releases our temporary `ANativeWindow_acquire` ref.
    let surface =
        unsafe { crate::ndk_media::sys::ANativeWindow_toSurface(env.get_raw(), guard.as_ptr()) };
    drop(guard);
    surface
}

#[cfg(not(target_os = "android"))]
pub fn acquire_host_input_surface(
    _env: &mut jni::JNIEnv,
    _expected_generation: i64,
) -> jni::sys::jobject {
    std::ptr::null_mut()
}

/// Telemetry snapshot for the Android host encoder (exposed via `Core.hostEncoderDiagnostics`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HostEncoderDiagnostics {
    pub native_enabled: bool,
    pub mode: String,
    pub codec: String,
    pub encoder_name: String,
    pub profile_tier: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub surface_generation: u64,
    pub applied_bitrate_bps: u32,
    pub effective_ceiling_bps: u32,
    pub encoded_frames: u64,
    pub keyframes: u64,
    pub dropped_frames: u64,
    pub idr_requests: u64,
    pub codec_errors: u64,
}

#[derive(Default)]
struct HostEncoderDiagMeta {
    mode: String,
    codec: String,
    encoder_name: String,
    profile_tier: String,
    width: u32,
    height: u32,
    fps: u32,
    surface_generation: u64,
}

static HOST_ENC_DIAG_META: OnceLock<Mutex<HostEncoderDiagMeta>> = OnceLock::new();
static HOST_ENC_APPLIED_BITRATE_BPS: AtomicU32 = AtomicU32::new(0);
static HOST_ENC_EFFECTIVE_CEILING_BPS: AtomicU32 = AtomicU32::new(0);
static HOST_ENC_ENCODED_FRAMES: AtomicU64 = AtomicU64::new(0);
static HOST_ENC_KEYFRAMES: AtomicU64 = AtomicU64::new(0);
static HOST_ENC_DROPPED_FRAMES: AtomicU64 = AtomicU64::new(0);
static HOST_ENC_IDR_REQUESTS: AtomicU64 = AtomicU64::new(0);
static HOST_ENC_CODEC_ERRORS: AtomicU64 = AtomicU64::new(0);

fn diag_meta() -> &'static Mutex<HostEncoderDiagMeta> {
    HOST_ENC_DIAG_META.get_or_init(|| {
        Mutex::new(HostEncoderDiagMeta {
            mode: "idle".to_string(),
            ..HostEncoderDiagMeta::default()
        })
    })
}

pub fn reset_host_encoder_diagnostics() {
    {
        let mut meta = diag_meta().lock().unwrap_or_else(|e| e.into_inner());
        meta.mode = "idle".to_string();
        meta.codec.clear();
        meta.encoder_name.clear();
        meta.profile_tier.clear();
        meta.width = 0;
        meta.height = 0;
        meta.fps = 0;
        meta.surface_generation = 0;
    }
    HOST_ENC_APPLIED_BITRATE_BPS.store(0, Ordering::Release);
    HOST_ENC_EFFECTIVE_CEILING_BPS.store(0, Ordering::Release);
    HOST_ENC_ENCODED_FRAMES.store(0, Ordering::Release);
    HOST_ENC_KEYFRAMES.store(0, Ordering::Release);
    HOST_ENC_DROPPED_FRAMES.store(0, Ordering::Release);
    HOST_ENC_IDR_REQUESTS.store(0, Ordering::Release);
    HOST_ENC_CODEC_ERRORS.store(0, Ordering::Release);
}

#[allow(clippy::too_many_arguments)]
pub fn record_host_encoder_started(
    mode: &str,
    codec: &str,
    encoder_name: &str,
    profile_tier: &str,
    width: u32,
    height: u32,
    fps: u32,
    surface_generation: u64,
    initial_bitrate_bps: u32,
) {
    {
        let mut meta = diag_meta().lock().unwrap_or_else(|e| e.into_inner());
        meta.mode = mode.to_string();
        meta.codec = codec.to_string();
        meta.encoder_name = encoder_name.to_string();
        meta.profile_tier = profile_tier.to_string();
        meta.width = width;
        meta.height = height;
        meta.fps = fps;
        meta.surface_generation = surface_generation;
    }
    HOST_ENC_APPLIED_BITRATE_BPS.store(initial_bitrate_bps, Ordering::Release);
    HOST_ENC_EFFECTIVE_CEILING_BPS.store(initial_bitrate_bps, Ordering::Release);
    HOST_ENC_ENCODED_FRAMES.store(0, Ordering::Release);
    HOST_ENC_KEYFRAMES.store(0, Ordering::Release);
    HOST_ENC_DROPPED_FRAMES.store(0, Ordering::Release);
    HOST_ENC_IDR_REQUESTS.store(0, Ordering::Release);
    HOST_ENC_CODEC_ERRORS.store(0, Ordering::Release);
}

#[inline]
pub fn record_host_encoder_bitrate(applied_bps: u32, effective_ceiling_bps: u32) {
    HOST_ENC_APPLIED_BITRATE_BPS.store(applied_bps, Ordering::Relaxed);
    HOST_ENC_EFFECTIVE_CEILING_BPS.store(effective_ceiling_bps, Ordering::Relaxed);
}

#[inline]
pub fn record_host_encoder_frame(is_keyframe: bool) {
    HOST_ENC_ENCODED_FRAMES.fetch_add(1, Ordering::Relaxed);
    if is_keyframe {
        HOST_ENC_KEYFRAMES.fetch_add(1, Ordering::Relaxed);
    }
}

#[inline]
pub fn record_host_encoder_drop() {
    HOST_ENC_DROPPED_FRAMES.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub fn record_host_encoder_idr_request() {
    HOST_ENC_IDR_REQUESTS.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub fn record_host_encoder_error() {
    HOST_ENC_CODEC_ERRORS.fetch_add(1, Ordering::Relaxed);
}

pub fn host_encoder_diagnostics_snapshot() -> HostEncoderDiagnostics {
    let meta = diag_meta().lock().unwrap_or_else(|e| e.into_inner());
    HostEncoderDiagnostics {
        native_enabled: is_native_host_encoder_enabled(),
        mode: meta.mode.clone(),
        codec: meta.codec.clone(),
        encoder_name: meta.encoder_name.clone(),
        profile_tier: meta.profile_tier.clone(),
        width: meta.width,
        height: meta.height,
        fps: meta.fps,
        surface_generation: meta.surface_generation,
        applied_bitrate_bps: HOST_ENC_APPLIED_BITRATE_BPS.load(Ordering::Acquire),
        effective_ceiling_bps: HOST_ENC_EFFECTIVE_CEILING_BPS.load(Ordering::Acquire),
        encoded_frames: HOST_ENC_ENCODED_FRAMES.load(Ordering::Acquire),
        keyframes: HOST_ENC_KEYFRAMES.load(Ordering::Acquire),
        dropped_frames: HOST_ENC_DROPPED_FRAMES.load(Ordering::Acquire),
        idr_requests: HOST_ENC_IDR_REQUESTS.load(Ordering::Acquire),
        codec_errors: HOST_ENC_CODEC_ERRORS.load(Ordering::Acquire),
    }
}
