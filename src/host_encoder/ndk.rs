//! Android NDK `AMediaCodec_createInputSurface()` hardware host encoder.
//!
//! Safety & ownership invariants:
//! - [`OwnedMediaCodec`] is moved into the dedicated `rc-host-ndk-enc` worker thread immediately
//!   after `AMediaCodec_start()`. No other thread ever invokes `AMediaCodec_*` functions.
//! - [`AndroidNdkHostEncoder::drop`] sets `control.request_stop()`, atomically removes the
//!   `NATIVE_HOST_SURFACE` slot (blocking any racing `acquireHostInputSurface` and checking
//!   exactly-once `DetachSurface`), joins `rc-host-ndk-enc` while `AcquiredWindow` stays alive,
//!   and finally drops `AcquiredWindow` (`ANativeWindow_release`) outside all locks.

use std::ffi::{CStr, CString};
use std::ptr;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rc_capture::CapturedFrame;
use rc_encode::{BitstreamFormat, Codec, EncodedFrame, Encoder, EncoderCaps};
use rc_pipeline::{CodecAccelerationEvidence, PipelineConfig};
use rc_types::{Error, Resolution, Result, Timestamp};

use crate::host_android::{
    push_detach_surface_command, push_native_host_encoded_frame, signal_native_encoder_failed,
};
use crate::ndk_media::{
    classify_codec_name_is_software, get_codec_candidates, sys, CodecCandidate,
};

use super::config::{
    align_even_dimension, build_encoder_fallback_plan, compute_safe_pts_delta_us,
    prepend_csd_if_missing, select_encoder_candidates_for_attempt, HostBitrateController,
    HostEncoderCapabilities, HostEncoderProfile, QP_I_MIN, QP_MIN, QP_P_MIN,
};
use super::encode_native_frame_payload;
use super::surface::{
    allocate_surface_generation, publish_native_surface, record_host_encoder_bitrate,
    record_host_encoder_error, record_host_encoder_frame, record_host_encoder_idr_request,
    record_host_encoder_started, take_native_surface_for_generation, AcquiredWindow,
    IdrThrottleState, NdkEncoderControl,
};

const DRAIN_TIMEOUT_US: i64 = 8_000;
const MAX_CONSECUTIVE_CODEC_ERRORS: u32 = 3;

/// Exclusive RAII owner of a configured/started `*mut AMediaCodec`.
///
/// Always owned by a single thread at a time (creator during open -> `rc-host-ndk-enc` worker
/// while active). `Drop` is the sole call site of `AMediaCodec_stop` and `AMediaCodec_delete`.
struct OwnedMediaCodec {
    ptr: *mut sys::AMediaCodec,
    started: bool,
}

unsafe impl Send for OwnedMediaCodec {}

impl OwnedMediaCodec {
    unsafe fn from_raw(ptr: *mut sys::AMediaCodec) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            Some(Self {
                ptr,
                started: false,
            })
        }
    }

    #[inline]
    fn as_ptr(&self) -> *mut sys::AMediaCodec {
        self.ptr
    }

    #[inline]
    fn mark_started(&mut self) {
        self.started = true;
    }
}

impl Drop for OwnedMediaCodec {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                if self.started {
                    let _ = sys::AMediaCodec_stop(self.ptr);
                }
                let _ = sys::AMediaCodec_delete(self.ptr);
            }
            self.ptr = ptr::null_mut();
            self.started = false;
        }
    }
}

/// Reads Android `CLOCK_MONOTONIC` in microseconds to align `VirtualDisplay` PTS timestamps.
#[allow(clippy::unnecessary_cast)]
fn monotonic_now_us() -> i64 {
    let mut ts = sys::Timespec::default();
    let rc = unsafe { sys::clock_gettime(sys::CLOCK_MONOTONIC, &mut ts) };
    if rc != 0 || ts.tv_sec < 0 || ts.tv_nsec < 0 {
        return 0;
    }
    (ts.tv_sec as i64)
        .saturating_mul(1_000_000)
        .saturating_add((ts.tv_nsec as i64) / 1_000)
}

fn device_sdk_int() -> i32 {
    let level = unsafe { sys::android_get_device_api_level() };
    if level > 0 {
        level
    } else {
        29
    }
}

/// Applies a single `i32` runtime parameter via `AMediaCodec_setParameters` and always deletes
/// the temporary `AMediaFormat`.
fn apply_param_i32(codec: *mut sys::AMediaCodec, key: &CStr, value: i32) {
    unsafe {
        let params = sys::AMediaFormat_new();
        if params.is_null() {
            return;
        }
        sys::AMediaFormat_setInt32(params, key.as_ptr(), value);
        let _ = sys::AMediaCodec_setParameters(codec, params);
        let _ = sys::AMediaFormat_delete(params);
    }
}

fn read_codec_name(codec: *mut sys::AMediaCodec) -> Option<String> {
    let mut out_name: *mut std::ffi::c_char = ptr::null_mut();
    let rc = unsafe { sys::AMediaCodec_getName(codec, &mut out_name) };
    if rc == sys::AMEDIA_OK && !out_name.is_null() {
        let name = unsafe { CStr::from_ptr(out_name) }
            .to_string_lossy()
            .into_owned();
        unsafe {
            sys::AMediaCodec_releaseName(codec, out_name);
        }
        if !name.is_empty() {
            return Some(name);
        }
    }
    None
}

struct OpenedCodec {
    codec: OwnedMediaCodec,
    window: AcquiredWindow,
    encoder_name: String,
    profile_tier: &'static str,
    acceleration: CodecAccelerationEvidence,
}

enum OpenTierError {
    /// Codec creation failed (NUL name or NULL codec) — retrying other tiers on the same candidate is pointless.
    CandidateUnavailable(String),
    /// Configure / createInputSurface / start failed for this tier — try the next fallback tier.
    TierFailed(String),
}

#[allow(clippy::too_many_arguments)]
fn try_open_candidate_tier(
    cand: &CodecCandidate,
    mime: &CStr,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    profile: HostEncoderProfile,
) -> std::result::Result<OpenedCodec, OpenTierError> {
    let raw_codec = if cand.name.is_empty() {
        unsafe { sys::AMediaCodec_createEncoderByType(mime.as_ptr()) }
    } else {
        let Ok(cname) = CString::new(cand.name.as_str()) else {
            return Err(OpenTierError::CandidateUnavailable(
                "encoder candidate name contains NUL byte".to_string(),
            ));
        };
        unsafe { sys::AMediaCodec_createCodecByName(cname.as_ptr()) }
    };
    let mut owned_codec = unsafe { OwnedMediaCodec::from_raw(raw_codec) }.ok_or_else(|| {
        OpenTierError::CandidateUnavailable(format!("create codec failed for {}", cand.name))
    })?;

    let fmt = unsafe { sys::AMediaFormat_new() };
    if fmt.is_null() {
        return Err(OpenTierError::CandidateUnavailable(
            "AMediaFormat_new returned null".to_string(),
        ));
    }

    unsafe {
        sys::AMediaFormat_setString(fmt, c"mime".as_ptr(), mime.as_ptr());
        sys::AMediaFormat_setInt32(fmt, c"width".as_ptr(), width as i32);
        sys::AMediaFormat_setInt32(fmt, c"height".as_ptr(), height as i32);
        sys::AMediaFormat_setInt32(fmt, c"color-format".as_ptr(), sys::COLOR_FORMAT_SURFACE);
        sys::AMediaFormat_setInt32(fmt, c"bitrate".as_ptr(), bitrate_bps as i32);
        sys::AMediaFormat_setInt32(fmt, c"frame-rate".as_ptr(), fps as i32);
        sys::AMediaFormat_setInt32(
            fmt,
            c"i-frame-interval".as_ptr(),
            profile.i_frame_interval_sec,
        );
        if let Some(mode) = profile.bitrate_mode {
            sys::AMediaFormat_setInt32(fmt, c"bitrate-mode".as_ptr(), mode);
        }
        if profile.set_operating_rate {
            sys::AMediaFormat_setInt32(fmt, c"operating-rate".as_ptr(), fps as i32);
        }
        if profile.set_max_b_frames_zero {
            sys::AMediaFormat_setInt32(fmt, c"max-bframes".as_ptr(), 0);
        }
        if profile.set_low_latency {
            sys::AMediaFormat_setInt32(fmt, c"low-latency".as_ptr(), 1);
        }
        if profile.set_qp_floor {
            sys::AMediaFormat_setInt32(fmt, c"video-qp-min".as_ptr(), QP_MIN);
            sys::AMediaFormat_setInt32(fmt, c"video-qp-i-min".as_ptr(), QP_I_MIN);
            sys::AMediaFormat_setInt32(fmt, c"video-qp-p-min".as_ptr(), QP_P_MIN);
        }
        if profile.set_priority_realtime {
            sys::AMediaFormat_setInt32(fmt, c"priority".as_ptr(), 0);
        }
    }

    let cfg_rc = unsafe {
        sys::AMediaCodec_configure(
            owned_codec.as_ptr(),
            fmt,
            ptr::null_mut(),
            ptr::null_mut(),
            sys::AMEDIACODEC_CONFIGURE_FLAG_ENCODE,
        )
    };
    unsafe {
        let _ = sys::AMediaFormat_delete(fmt);
    }
    if cfg_rc != sys::AMEDIA_OK {
        return Err(OpenTierError::TierFailed(format!(
            "AMediaCodec_configure failed rc={cfg_rc} tier={}",
            profile.tier_name
        )));
    }

    let mut raw_window: *mut sys::ANativeWindow = ptr::null_mut();
    let surf_rc =
        unsafe { sys::AMediaCodec_createInputSurface(owned_codec.as_ptr(), &mut raw_window) };
    if surf_rc != sys::AMEDIA_OK {
        return Err(OpenTierError::TierFailed(format!(
            "AMediaCodec_createInputSurface failed rc={surf_rc} tier={}",
            profile.tier_name
        )));
    }
    let Some(window) = (unsafe { AcquiredWindow::from_owned_raw(raw_window) }) else {
        return Err(OpenTierError::TierFailed(format!(
            "AMediaCodec_createInputSurface returned null window tier={}",
            profile.tier_name
        )));
    };

    let start_rc = unsafe { sys::AMediaCodec_start(owned_codec.as_ptr()) };
    if start_rc != sys::AMEDIA_OK {
        // Delete codec BEFORE releasing ANativeWindow to uphold the HAL teardown invariant.
        drop(owned_codec);
        drop(window);
        return Err(OpenTierError::TierFailed(format!(
            "AMediaCodec_start failed rc={start_rc} tier={}",
            profile.tier_name
        )));
    }
    owned_codec.mark_started();

    let queried_name = read_codec_name(owned_codec.as_ptr());
    let fallback_name = if cand.name.is_empty() {
        mime.to_str().unwrap_or("mediacodec")
    } else {
        cand.name.as_str()
    };
    let encoder_name = queried_name
        .clone()
        .unwrap_or_else(|| fallback_name.to_string());
    let acceleration = if !cand.name.is_empty() {
        if cand.hardware && !classify_codec_name_is_software(&encoder_name) {
            CodecAccelerationEvidence::VerifiedHardware
        } else {
            CodecAccelerationEvidence::Software
        }
    } else if let Some(actual) = queried_name.as_deref() {
        if classify_codec_name_is_software(actual) {
            CodecAccelerationEvidence::Software
        } else {
            CodecAccelerationEvidence::DeclaredHardware
        }
    } else {
        // 通用 MIME 回退且无法查询组件名时严禁虚构硬件加速。
        CodecAccelerationEvidence::Unverified
    };

    Ok(OpenedCodec {
        codec: owned_codec,
        window,
        encoder_name,
        profile_tier: profile.tier_name,
        acceleration,
    })
}

fn drain_worker_loop(
    owned_codec: OwnedMediaCodec,
    control: Arc<NdkEncoderControl>,
    generation: u64,
    codec: Codec,
    initial_bitrate: u32,
    fps: u32,
) {
    let start_instant = Instant::now();
    let mut bitrate_ctrl = HostBitrateController::new(initial_bitrate, fps, 0);
    let mut idr_throttle = IdrThrottleState::new();
    let mut csd_buffer: Option<Vec<u8>> = None;
    let mut consecutive_errors: u32 = 0;
    let mut info = sys::AMediaCodecBufferInfo::default();

    let signal_failure = |reason: &str| {
        if rc_client_core::debug_log::is_debug_log_enabled() {
            rc_client_core::debug_log::log_host_event(&format!(
                "ndk_host_enc fatal gen={generation} codec={} reason={reason}",
                codec.as_str()
            ));
        }
        // Release-mark control BEFORE signaling FRAME_QUEUE so early startup failures are never lost.
        control.mark_failed();
        signal_native_encoder_failed(generation);
    };

    while !control.is_stopped() {
        let now = Instant::now();
        let now_ms = now.saturating_duration_since(start_instant).as_millis() as u64;

        if let Some(new_ceiling) = control.take_pending_bitrate() {
            if let Some(applied) = bitrate_ctrl.set_ceiling(new_ceiling, now_ms) {
                apply_param_i32(owned_codec.as_ptr(), c"video-bitrate", applied as i32);
            }
            record_host_encoder_bitrate(
                bitrate_ctrl.applied_bps(),
                bitrate_ctrl.effective_ceiling_bps(),
            );
        }

        if control.take_pending_idr() {
            let _ = bitrate_ctrl.on_idr_requested();
            if idr_throttle.request(now) {
                apply_param_i32(owned_codec.as_ptr(), c"request-sync", 0);
                record_host_encoder_idr_request();
            }
        } else if idr_throttle.flush_deferred(now) {
            apply_param_i32(owned_codec.as_ptr(), c"request-sync", 0);
            record_host_encoder_idr_request();
        }

        let idx = unsafe {
            sys::AMediaCodec_dequeueOutputBuffer(owned_codec.as_ptr(), &mut info, DRAIN_TIMEOUT_US)
        };

        if idx >= 0 {
            consecutive_errors = 0;
            let u_idx = idx as usize;
            let mut extracted: Option<Vec<u8>> = None;

            if info.offset >= 0 && info.size > 0 {
                let mut out_size: usize = 0;
                let buf_ptr = unsafe {
                    sys::AMediaCodec_getOutputBuffer(owned_codec.as_ptr(), u_idx, &mut out_size)
                };
                let start = info.offset as usize;
                let len = info.size as usize;
                if !buf_ptr.is_null() && start.checked_add(len).is_some_and(|end| end <= out_size) {
                    let slice = unsafe { std::slice::from_raw_parts(buf_ptr.add(start), len) };
                    extracted = Some(slice.to_vec());
                }
            }

            // Always release the MediaCodec output buffer promptly before further processing.
            unsafe {
                let _ = sys::AMediaCodec_releaseOutputBuffer(owned_codec.as_ptr(), u_idx, false);
            }

            let is_config = (info.flags & sys::AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG) != 0;
            let is_eos = (info.flags & sys::AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM) != 0;

            if let Some(bytes) = extracted {
                if is_config {
                    csd_buffer = Some(bytes);
                } else {
                    let frame_now = Instant::now();
                    let frame_ms = frame_now
                        .saturating_duration_since(start_instant)
                        .as_millis() as u64;
                    let is_keyframe = (info.flags & sys::AMEDIACODEC_BUFFER_FLAG_KEY_FRAME) != 0;
                    if is_keyframe {
                        idr_throttle.on_keyframe_emitted(frame_now);
                    }
                    if let Some(next_bps) =
                        bitrate_ctrl.on_encoded_frame(bytes.len(), is_keyframe, frame_ms)
                    {
                        apply_param_i32(owned_codec.as_ptr(), c"video-bitrate", next_bps as i32);
                    }
                    record_host_encoder_bitrate(
                        bitrate_ctrl.applied_bps(),
                        bitrate_ctrl.effective_ceiling_bps(),
                    );
                    record_host_encoder_frame(is_keyframe);

                    let payload = if is_keyframe {
                        prepend_csd_if_missing(bytes, csd_buffer.as_deref(), codec)
                    } else {
                        bytes
                    };
                    let delta_us =
                        compute_safe_pts_delta_us(info.presentation_time_us, monotonic_now_us());
                    let overflow_needs_idr =
                        push_native_host_encoded_frame(generation, payload, is_keyframe, delta_us);
                    if overflow_needs_idr {
                        let _ = bitrate_ctrl.on_idr_requested();
                        if idr_throttle.request(frame_now) {
                            apply_param_i32(owned_codec.as_ptr(), c"request-sync", 0);
                            record_host_encoder_idr_request();
                        }
                    }
                }
            }

            if is_eos {
                if !control.is_stopped() {
                    record_host_encoder_error();
                    signal_failure("unexpected HAL EOS");
                }
                break;
            }
        } else if idx == sys::AMEDIACODEC_INFO_TRY_AGAIN_LATER {
            // TRY_AGAIN_LATER: do NOT reset `consecutive_errors` so wedged codecs still trip.
            let idle_now = Instant::now();
            let idle_ms = idle_now
                .saturating_duration_since(start_instant)
                .as_millis() as u64;
            if let Some(idle_bps) = bitrate_ctrl.on_idle_tick(idle_ms) {
                apply_param_i32(owned_codec.as_ptr(), c"video-bitrate", idle_bps as i32);
                record_host_encoder_bitrate(
                    bitrate_ctrl.applied_bps(),
                    bitrate_ctrl.effective_ceiling_bps(),
                );
            }
            if idr_throttle.flush_deferred(idle_now) {
                apply_param_i32(owned_codec.as_ptr(), c"request-sync", 0);
                record_host_encoder_idr_request();
            }
        } else if idx == sys::AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED
            || idx == sys::AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED
        {
            continue;
        } else {
            consecutive_errors = consecutive_errors.saturating_add(1);
            record_host_encoder_error();
            if consecutive_errors >= MAX_CONSECUTIVE_CODEC_ERRORS {
                signal_failure(&format!("dequeueOutputBuffer error idx={idx}"));
                break;
            }
            std::thread::sleep(Duration::from_millis(4));
        }
    }

    // `owned_codec` drops here on the sole owner thread (stop + delete).
    drop(owned_codec);
}

/// Rust-native Android NDK `AMediaCodec_createInputSurface()` host hardware encoder.
pub struct AndroidNdkHostEncoder {
    codec: Codec,
    generation: u64,
    control: Arc<NdkEncoderControl>,
    worker: Option<JoinHandle<()>>,
    acceleration: CodecAccelerationEvidence,
}

impl AndroidNdkHostEncoder {
    pub fn acceleration(&self) -> CodecAccelerationEvidence {
        self.acceleration
    }

    pub fn open_with_policy(cfg: &PipelineConfig, require_hardware: bool) -> Result<Self> {
        let mime: &CStr = match cfg.codec {
            Codec::H264 => c"video/avc",
            Codec::Hevc => c"video/hevc",
            Codec::Av1 => {
                return Err(Error::Encoder(
                    "Android NDK host encoder does not support AV1".to_string(),
                ));
            }
        };

        let even_w = align_even_dimension(cfg.resolution.width);
        let even_h = align_even_dimension(cfg.resolution.height);
        let fps = cfg.fps.clamp(10, 120);
        let initial_bitrate = HostBitrateController::clamp_ceiling(cfg.bitrate_bps);
        let sdk_int = device_sdk_int();

        let candidates = select_encoder_candidates_for_attempt(
            cfg.codec,
            &get_codec_candidates(),
            require_hardware,
        );
        if candidates.is_empty() {
            return Err(Error::Encoder(format!(
                "no compatible Android NDK encoder candidate for {}",
                cfg.codec.as_str()
            )));
        }

        let mut last_err = format!("failed to open Android NDK {} encoder", cfg.codec.as_str());
        let mut opened: Option<OpenedCodec> = None;

        'outer: for cand in &candidates {
            let caps = HostEncoderCapabilities::from(cand);
            let plan = build_encoder_fallback_plan(&caps, sdk_int);
            for profile in plan {
                match try_open_candidate_tier(
                    cand,
                    mime,
                    even_w,
                    even_h,
                    fps,
                    initial_bitrate,
                    profile,
                ) {
                    Ok(ok) => {
                        if require_hardware && !ok.acceleration.is_hardware() {
                            last_err = format!(
                                "encoder {} is not confirmed hardware ({:?}), rejected by require_hardware policy",
                                ok.encoder_name, ok.acceleration
                            );
                            // Destroy codec BEFORE window per HAL teardown invariant.
                            let OpenedCodec { codec, window, .. } = ok;
                            drop(codec);
                            drop(window);
                            break;
                        }
                        opened = Some(ok);
                        break 'outer;
                    }
                    Err(OpenTierError::CandidateUnavailable(e)) => {
                        last_err = e;
                        break;
                    }
                    Err(OpenTierError::TierFailed(e)) => {
                        last_err = e;
                    }
                }
            }
        }

        let OpenedCodec {
            codec: owned_codec,
            window,
            encoder_name,
            profile_tier,
            acceleration,
        } = opened.ok_or(Error::Encoder(last_err))?;

        let generation = allocate_surface_generation();
        let control = Arc::new(NdkEncoderControl::new());
        let worker_control = Arc::clone(&control);
        let codec_kind = cfg.codec;

        // Record diagnostics metadata BEFORE spawning so an immediate worker error counter is
        // never clobbered; reset if spawn fails.
        record_host_encoder_started(
            "ndk_surface",
            codec_kind.as_str(),
            &encoder_name,
            profile_tier,
            even_w,
            even_h,
            fps,
            generation,
            initial_bitrate,
        );

        // Spawn worker BEFORE publishing surface so a spawn error cannot leave an orphan slot.
        let worker = std::thread::Builder::new()
            .name("rc-host-ndk-enc".to_string())
            .spawn(move || {
                drain_worker_loop(
                    owned_codec,
                    worker_control,
                    generation,
                    codec_kind,
                    initial_bitrate,
                    fps,
                );
            })
            .map_err(|e| {
                super::surface::reset_host_encoder_diagnostics();
                Error::Encoder(format!("spawn rc-host-ndk-enc failed: {e}"))
            })?;

        publish_native_surface(
            generation,
            window,
            even_w,
            even_h,
            codec_kind,
            Arc::clone(&control),
        );
        if rc_client_core::debug_log::is_debug_log_enabled() {
            rc_client_core::debug_log::log_host_event(&format!(
                "ndk_host_enc opened gen={generation} codec={} name={encoder_name} tier={profile_tier} {even_w}x{even_h}@{fps}fps bitrate={initial_bitrate}",
                codec_kind.as_str(),
            ));
        }

        Ok(Self {
            codec: codec_kind,
            generation,
            control,
            worker: Some(worker),
            acceleration,
        })
    }
}

impl Drop for AndroidNdkHostEncoder {
    fn drop(&mut self) {
        // 1. Signal worker stop.
        self.control.request_stop();
        // 2. Atomically clear NATIVE_HOST_SURFACE slot BEFORE joining so no new
        //    `acquireHostInputSurface(gen)` can race codec teardown.
        let (owned_window, should_emit_detach) =
            take_native_surface_for_generation(self.generation);
        // 3. Emit DetachSurface outside the leaf lock if Capture hasn't already emitted it.
        if should_emit_detach {
            push_detach_surface_command(self.generation);
        }
        // 4. Join worker (OwnedMediaCodec stops + deletes while `owned_window` stays alive).
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        // 5. Release our ANativeWindow reference strictly outside all locks.
        drop(owned_window);
    }
}

impl Encoder for AndroidNdkHostEncoder {
    fn is_pre_encoded_passthrough(&self) -> bool {
        true
    }

    fn encode(
        &mut self,
        frame: &CapturedFrame,
        _force_idr: bool,
        _deadline_ts: Timestamp,
    ) -> Result<EncodedFrame> {
        encode_native_frame_payload(self.codec, frame)
    }

    fn capabilities(&self) -> EncoderCaps {
        let profiles: &'static [u8] = match self.codec {
            Codec::Hevc => &[1],
            _ => &[66, 77, 100],
        };
        EncoderCaps {
            codec: self.codec,
            hardware: self.acceleration.is_hardware(),
            max_resolution: Resolution::new(3840, 2160),
            bitstream_format: BitstreamFormat::AnnexB,
            profiles,
        }
    }

    fn set_bitrate(&mut self, bps: u32) -> Result<()> {
        if bps == 0 {
            return Err(Error::InvalidConfig("bitrate must be > 0".to_string()));
        }
        self.control.set_bitrate(bps);
        Ok(())
    }

    fn request_idr(&mut self) {
        self.control.request_idr();
    }

    fn flush(&mut self) -> Result<Vec<EncodedFrame>> {
        Ok(Vec::new())
    }
}
