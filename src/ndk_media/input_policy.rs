#![cfg_attr(not(target_os = "android"), allow(dead_code))]
//! Cross-platform testable input-dequeue policy, buffer-capacity recovery helpers,
//! and lock-free diagnostics / throttled debug logging for Android `AMediaCodec`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

/// Android NDK `AMEDIACODEC_INFO_TRY_AGAIN_LATER` (`-1`). Any value `< -1` is a codec error.
pub(super) const AMEDIACODEC_INFO_TRY_AGAIN_LATER: isize = -1;

/// P-frame input dequeue retry slices (total 12 ms < 16.67 ms @ 60 fps).
/// Absorbs transient 6–11 ms high-res HEVC hardware decode bursts without breaking the
/// reference chain or backing up core's 60 fps async decode queue (`cap = 2`).
pub(super) const P_FRAME_DEQUEUE_SLICES_US: &[i64] = &[1_500, 3_500, 3_500, 3_500];

/// IDR input dequeue retry slices (total 20 ms).
pub(super) const IDR_DEQUEUE_SLICES_US: &[i64] = &[2_000, 4_000, 4_000, 5_000, 5_000];

/// Bounded post-flush IDR retry slices (total 6 ms; combined IDR ceiling <= 26 ms).
pub(super) const IDR_POST_FLUSH_SLICES_US: &[i64] = &[2_000, 4_000];

/// Dequeue duration threshold (4 ms) for emitting rate-limited slow-dequeue telemetry.
pub(super) const SLOW_DEQUEUE_LOG_THRESHOLD_US: u64 = 4_000;

/// Minimum interval (500 ms) between debug-log emissions for the same diagnostic event kind.
pub(super) const DIAG_LOG_COOLDOWN_MS: u64 = 500;

/// Sentinel stored in atomic cooldown slots when no event has been emitted yet.
/// Distinct from `0 ms` uptime so first-millisecond events never collide with the unset state.
pub(super) const THROTTLE_UNSET: u64 = u64::MAX;

/// Upper bound (4 MiB) for `max-input-size` recovery hints on oversized high-res IDRs.
pub(super) const MAX_INPUT_SIZE_HINT_CAP_BYTES: usize = 4 * 1024 * 1024;

/// Granularity (256 KiB) for rounding up `max-input-size` recovery hints.
pub(super) const INPUT_SIZE_HINT_STEP_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InputDequeueOutcome {
    Acquired { index: usize, retries: u32 },
    TimedOut { retries: u32 },
    CodecError { code: isize, retries: u32 },
}

/// Runs bounded `AMediaCodec_dequeueInputBuffer` retries with drainer wakeups on `TRY_AGAIN_LATER`
/// and immediate abort on negative codec errors (`< -1`).
pub(super) fn dequeue_input_with_policy<F, W>(
    slices_us: &[i64],
    mut dequeue: F,
    mut wake_drainer: W,
) -> InputDequeueOutcome
where
    F: FnMut(i64) -> isize,
    W: FnMut(),
{
    let mut retries = 0u32;
    for (attempt, &timeout_us) in slices_us.iter().enumerate() {
        let idx = dequeue(timeout_us);
        if idx >= 0 {
            return InputDequeueOutcome::Acquired {
                index: idx as usize,
                retries,
            };
        }
        if idx < AMEDIACODEC_INFO_TRY_AGAIN_LATER {
            return InputDequeueOutcome::CodecError { code: idx, retries };
        }
        retries = retries.saturating_add(1);
        if attempt + 1 < slices_us.len() {
            wake_drainer();
        }
    }
    InputDequeueOutcome::TimedOut { retries }
}

/// Computes the next strictly larger `max-input-size` hint (rounded up to 256 KiB, capped at 4 MiB).
/// Returns `None` when `data_len` is 0, exceeds the 4 MiB cap, or cannot grow beyond `current_hint`.
pub(super) fn compute_next_max_input_size(current_hint: usize, data_len: usize) -> Option<usize> {
    if data_len == 0 || data_len > MAX_INPUT_SIZE_HINT_CAP_BYTES {
        return None;
    }
    let rounded = data_len
        .div_ceil(INPUT_SIZE_HINT_STEP_BYTES)
        .saturating_mul(INPUT_SIZE_HINT_STEP_BYTES)
        .min(MAX_INPUT_SIZE_HINT_CAP_BYTES);
    (rounded > current_hint).then_some(rounded)
}

/// Builds the ordered `(low_latency, vendor_keys, apply_max_input_size)` configuration attempts
/// for a decoder candidate.
///
/// - When `min_input_buffer_bytes == 0`, returns the exact legacy sequence with zero extra attempts.
/// - When `min_input_buffer_bytes > 0`, tries all modes with `apply_max_input_size = true` first
///   so a rejected vendor key does not prematurely drop the `max-input-size` hint, then falls back
///   to omitting `max-input-size` if the OEM driver rejects explicit `max-input-size`.
pub(super) fn build_configure_try_modes(
    low_latency: bool,
    min_input_buffer_bytes: usize,
) -> Vec<(bool, bool, bool)> {
    let base: &[(bool, bool)] = if low_latency {
        &[(true, true), (true, false), (false, false)]
    } else {
        &[(false, false)]
    };
    if min_input_buffer_bytes == 0 {
        return base.iter().map(|&(ll, vk)| (ll, vk, false)).collect();
    }
    let mut modes = Vec::with_capacity(base.len() * 2);
    for &(ll, vk) in base {
        modes.push((ll, vk, true));
    }
    for &(ll, vk) in base {
        modes.push((ll, vk, false));
    }
    modes
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct InputDiagSnapshot {
    pub(super) input_dequeue_retries: u64,
    pub(super) input_dequeue_timeouts: u64,
    pub(super) input_dequeue_errors: u64,
    pub(super) input_buffer_too_small: u64,
    pub(super) need_keyframe_returns: u64,
    pub(super) input_dequeue_max_us: u64,
    pub(super) decode_max_us: u64,
}

static DIAG_INPUT_DEQUEUE_RETRIES: AtomicU64 = AtomicU64::new(0);
static DIAG_INPUT_DEQUEUE_TIMEOUTS: AtomicU64 = AtomicU64::new(0);
static DIAG_INPUT_DEQUEUE_ERRORS: AtomicU64 = AtomicU64::new(0);
static DIAG_INPUT_BUFFER_TOO_SMALL: AtomicU64 = AtomicU64::new(0);
static DIAG_NEED_KEYFRAME_RETURNS: AtomicU64 = AtomicU64::new(0);
static DIAG_INPUT_DEQUEUE_MAX_US: AtomicU64 = AtomicU64::new(0);
static DIAG_DECODE_MAX_US: AtomicU64 = AtomicU64::new(0);

static DIAG_CLOCK_ORIGIN: OnceLock<Instant> = OnceLock::new();
pub(super) static THROTTLE_TIMEOUT: AtomicU64 = AtomicU64::new(THROTTLE_UNSET);
pub(super) static THROTTLE_ERROR: AtomicU64 = AtomicU64::new(THROTTLE_UNSET);
pub(super) static THROTTLE_TOO_SMALL: AtomicU64 = AtomicU64::new(THROTTLE_UNSET);
pub(super) static THROTTLE_SLOW: AtomicU64 = AtomicU64::new(THROTTLE_UNSET);

pub(super) fn reset_input_diagnostics() {
    DIAG_INPUT_DEQUEUE_RETRIES.store(0, Ordering::Release);
    DIAG_INPUT_DEQUEUE_TIMEOUTS.store(0, Ordering::Release);
    DIAG_INPUT_DEQUEUE_ERRORS.store(0, Ordering::Release);
    DIAG_INPUT_BUFFER_TOO_SMALL.store(0, Ordering::Release);
    DIAG_NEED_KEYFRAME_RETURNS.store(0, Ordering::Release);
    DIAG_INPUT_DEQUEUE_MAX_US.store(0, Ordering::Release);
    DIAG_DECODE_MAX_US.store(0, Ordering::Release);
    THROTTLE_TIMEOUT.store(THROTTLE_UNSET, Ordering::Release);
    THROTTLE_ERROR.store(THROTTLE_UNSET, Ordering::Release);
    THROTTLE_TOO_SMALL.store(THROTTLE_UNSET, Ordering::Release);
    THROTTLE_SLOW.store(THROTTLE_UNSET, Ordering::Release);
}

pub(super) fn input_diag_snapshot() -> InputDiagSnapshot {
    InputDiagSnapshot {
        input_dequeue_retries: DIAG_INPUT_DEQUEUE_RETRIES.load(Ordering::Acquire),
        input_dequeue_timeouts: DIAG_INPUT_DEQUEUE_TIMEOUTS.load(Ordering::Acquire),
        input_dequeue_errors: DIAG_INPUT_DEQUEUE_ERRORS.load(Ordering::Acquire),
        input_buffer_too_small: DIAG_INPUT_BUFFER_TOO_SMALL.load(Ordering::Acquire),
        need_keyframe_returns: DIAG_NEED_KEYFRAME_RETURNS.load(Ordering::Acquire),
        input_dequeue_max_us: DIAG_INPUT_DEQUEUE_MAX_US.load(Ordering::Acquire),
        decode_max_us: DIAG_DECODE_MAX_US.load(Ordering::Acquire),
    }
}

#[inline]
pub(super) fn record_input_dequeue_retries(count: u64) {
    if count > 0 {
        DIAG_INPUT_DEQUEUE_RETRIES.fetch_add(count, Ordering::Relaxed);
    }
}

#[inline]
pub(super) fn record_input_dequeue_timeout() {
    DIAG_INPUT_DEQUEUE_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(super) fn record_input_dequeue_error() {
    DIAG_INPUT_DEQUEUE_ERRORS.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(super) fn record_input_buffer_too_small() {
    DIAG_INPUT_BUFFER_TOO_SMALL.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(super) fn record_need_keyframe_return() {
    DIAG_NEED_KEYFRAME_RETURNS.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(super) fn observe_input_dequeue_us(us: u64) {
    DIAG_INPUT_DEQUEUE_MAX_US.fetch_max(us, Ordering::Relaxed);
}

#[inline]
pub(super) fn observe_decode_us(us: u64) {
    DIAG_DECODE_MAX_US.fetch_max(us, Ordering::Relaxed);
}

/// RAII timer that records the peak `decode()` duration across every return path.
pub(super) struct DecodeDurationGuard {
    start: Instant,
}

impl DecodeDurationGuard {
    #[inline]
    pub(super) fn start() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

impl Drop for DecodeDurationGuard {
    fn drop(&mut self) {
        let elapsed_us = u64::try_from(self.start.elapsed().as_micros()).unwrap_or(u64::MAX);
        observe_decode_us(elapsed_us);
    }
}

/// Pure, deterministic throttled diagnostic event helper.
/// Never invokes `msg_fn` when `enabled == false` or while within `DIAG_LOG_COOLDOWN_MS`.
pub(super) fn try_emit_diag_event_with<F, S>(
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
    let clamped = now_ms.min(THROTTLE_UNSET - 1);
    loop {
        let prev = slot.load(Ordering::Acquire);
        let allow = prev == THROTTLE_UNSET || clamped.saturating_sub(prev) >= DIAG_LOG_COOLDOWN_MS;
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

#[inline]
fn diag_uptime_ms() -> u64 {
    let origin = DIAG_CLOCK_ORIGIN.get_or_init(Instant::now);
    u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Hot-path rate-limited `[EVT CLIENT]` diagnostic logger.
/// When debug logging is disabled, performs only a single `Relaxed` atomic load (zero `Instant::now()`,
/// zero formatting, zero allocations).
#[inline]
pub(super) fn emit_diag_event_throttled<F>(slot: &AtomicU64, msg_fn: F)
where
    F: FnOnce() -> String,
{
    if !rc_client_core::debug_log::is_debug_log_enabled() {
        return;
    }
    let now_ms = diag_uptime_ms();
    let _ = try_emit_diag_event_with(true, slot, now_ms, msg_fn, |msg| {
        rc_client_core::debug_log::log_client_event(msg);
    });
}
