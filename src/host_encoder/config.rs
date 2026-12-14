//! Pure cross-platform configuration, SoC fallback planner, VFR bitrate controller,
//! Annex-B CSD prepending, and PTS alignment helpers for the Android NDK host encoder.

use std::collections::HashSet;

use rc_encode::Codec;

use crate::annexb::{inspect_annexb, inspect_hevc_annexb};
use crate::ndk_media::{classify_codec_name_is_software, CodecCandidate};

/// Matches `MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR`.
pub const BITRATE_MODE_VBR: i32 = 1;
/// Matches `MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR`.
pub const BITRATE_MODE_CBR: i32 = 2;

pub const LONG_GOP_INTERVAL_SEC: i32 = 60;
pub const COMPAT_GOP_INTERVAL_SEC: i32 = 30;
pub const FALLBACK_GOP_INTERVAL_SEC: i32 = 10;

pub const QP_MIN: i32 = 18;
pub const QP_I_MIN: i32 = 16;
pub const QP_P_MIN: i32 = 20;

pub const MIN_BITRATE_BPS: u32 = 500_000;
pub const MAX_BITRATE_BPS: u32 = 60_000_000;
pub const MAX_PTS_LAG_US: i64 = 1_000_000;

const MIN_HOST_HW_ENCODER_WIDTH: u32 = 640;
const MIN_HOST_HW_ENCODER_HEIGHT: u32 = 480;
/// Cap HEVC hardware candidates to keep `pipeline_factory` FPS-retry fallback under ~100ms.
const MAX_HEVC_HW_CANDIDATES: usize = 2;
const MAX_H264_NAMED_CANDIDATES: usize = 3;

const PEAK_CEILING_RATIO: f64 = 1.35;
const RECOVERY_CEILING_RATIO: f64 = 1.05;
const LOW_MOTION_TRIGGER_RATIO: f64 = 0.20;
const MOTION_WAKE_RATIO: f64 = 0.35;
const LOW_MOTION_TARGET_RATIO: f64 = 0.25;
const PEAK_CLAMP_FLOOR_RATIO: f64 = 0.55;
const VFR_LOW_FPS_RATIO: f64 = 0.70;
const VFR_HEADROOM_FACTOR: f64 = 1.15;
const VFR_MIN_SCALE: f64 = 0.25;
const MOTION_WAKE_MIN_FRAMES: u32 = 3;
const WINDOW_MS: u64 = 500;
const IDLE_TIMEOUT_MS: u64 = 1_000;

/// Aligns width/height to even dimensions >= 2 as required by YUV 4:2:0 hardware encoders.
#[inline]
pub fn align_even_dimension(v: u32) -> u32 {
    v.max(2) & !1
}

/// Capabilities of a candidate MediaCodec encoder used to build its fallback configuration plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostEncoderCapabilities {
    pub supports_vbr: bool,
    pub supports_cbr: bool,
    pub supports_low_latency: bool,
}

impl From<&CodecCandidate> for HostEncoderCapabilities {
    fn from(c: &CodecCandidate) -> Self {
        Self {
            supports_vbr: c.supports_vbr,
            supports_cbr: c.supports_cbr,
            supports_low_latency: c.low_latency,
        }
    }
}

/// One tier in the progressive `AMediaCodec_configure` fallback ladder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostEncoderProfile {
    pub tier_name: &'static str,
    pub bitrate_mode: Option<i32>,
    pub i_frame_interval_sec: i32,
    pub set_operating_rate: bool,
    pub set_max_b_frames_zero: bool,
    pub set_low_latency: bool,
    pub set_qp_floor: bool,
    pub set_priority_realtime: bool,
}

/// Builds a deduplicated progressive fallback ladder matching Kotlin `HostEncoderConfig.kt`:
/// `vbr-full` -> `vbr-long-gop` -> `vbr-compat` -> `cbr-long-gop` -> `minimal-safe`.
pub fn build_encoder_fallback_plan(
    caps: &HostEncoderCapabilities,
    sdk_int: i32,
) -> Vec<HostEncoderProfile> {
    let mut raw = Vec::with_capacity(5);
    if caps.supports_vbr {
        raw.push(HostEncoderProfile {
            tier_name: "vbr-full",
            bitrate_mode: Some(BITRATE_MODE_VBR),
            i_frame_interval_sec: LONG_GOP_INTERVAL_SEC,
            set_operating_rate: true,
            set_max_b_frames_zero: true,
            set_low_latency: sdk_int >= 30 && caps.supports_low_latency,
            set_qp_floor: sdk_int >= 31,
            set_priority_realtime: true,
        });
        raw.push(HostEncoderProfile {
            tier_name: "vbr-long-gop",
            bitrate_mode: Some(BITRATE_MODE_VBR),
            i_frame_interval_sec: LONG_GOP_INTERVAL_SEC,
            set_operating_rate: false,
            set_max_b_frames_zero: true,
            set_low_latency: false,
            set_qp_floor: false,
            set_priority_realtime: true,
        });
        raw.push(HostEncoderProfile {
            tier_name: "vbr-compat",
            bitrate_mode: Some(BITRATE_MODE_VBR),
            i_frame_interval_sec: COMPAT_GOP_INTERVAL_SEC,
            set_operating_rate: false,
            set_max_b_frames_zero: false,
            set_low_latency: false,
            set_qp_floor: false,
            set_priority_realtime: false,
        });
    }
    if caps.supports_cbr {
        raw.push(HostEncoderProfile {
            tier_name: "cbr-long-gop",
            bitrate_mode: Some(BITRATE_MODE_CBR),
            i_frame_interval_sec: COMPAT_GOP_INTERVAL_SEC,
            set_operating_rate: false,
            set_max_b_frames_zero: true,
            set_low_latency: sdk_int >= 30 && caps.supports_low_latency,
            set_qp_floor: false,
            set_priority_realtime: true,
        });
    }
    raw.push(HostEncoderProfile {
        tier_name: "minimal-safe",
        bitrate_mode: None,
        i_frame_interval_sec: FALLBACK_GOP_INTERVAL_SEC,
        set_operating_rate: false,
        set_max_b_frames_zero: false,
        set_low_latency: false,
        set_qp_floor: false,
        set_priority_realtime: false,
    });

    let mut seen = HashSet::with_capacity(raw.len());
    raw.into_iter()
        .filter(|p| {
            seen.insert((
                p.bitrate_mode,
                p.i_frame_interval_sec,
                p.set_operating_rate,
                p.set_max_b_frames_zero,
                p.set_low_latency,
                p.set_qp_floor,
                p.set_priority_realtime,
            ))
        })
        .collect()
}

/// Selects encoder candidates for the requested host codec.
///
/// Safety invariants:
/// - `Codec::Hevc`: **strictly hardware encoders only** (`encoder && hardware && >= 640x480`),
///   capped at [`MAX_HEVC_HW_CANDIDATES`], and **never** appends software HEVC or a generic
///   `createEncoderByType("video/hevc")` fallback (so OEM HEVC failure immediately falls back
///   to hardware H.264 rather than CPU software HEVC).
/// - `Codec::H264`: hardware-first, capped at [`MAX_H264_NAMED_CANDIDATES`], followed by a
///   generic MIME fallback (`name = ""`) for `AMediaCodec_createEncoderByType("video/avc")`.
/// - `Codec::Av1`: unsupported on Android host -> empty list.
#[cfg(test)]
pub fn select_encoder_candidates(codec_kind: Codec, all: &[CodecCandidate]) -> Vec<CodecCandidate> {
    select_encoder_candidates_for_attempt(codec_kind, all, false)
}

/// 按尝试策略筛选 Android 被控端编码候选列表。
///
/// - `require_hardware == true` 时仅允许显式硬件且非已知软件组件名的候选；
///   若 `all` 完全未含编码候选（旧版 APK），仅允许回退通用 MIME 且标记 `hardware: false`（由运行时
///   `AMediaCodec_getName` 复核拒绝软件实现），绝不虚构 `hardware: true`。
pub fn select_encoder_candidates_for_attempt(
    codec_kind: Codec,
    all: &[CodecCandidate],
    require_hardware: bool,
) -> Vec<CodecCandidate> {
    match codec_kind {
        Codec::Hevc => {
            let mut matched: Vec<CodecCandidate> = all
                .iter()
                .filter(|c| {
                    c.encoder
                        && c.hardware
                        && !c.name.is_empty()
                        && !classify_codec_name_is_software(&c.name)
                        && Codec::parse_lossy(&c.codec) == Some(Codec::Hevc)
                        && c.max_width >= MIN_HOST_HW_ENCODER_WIDTH
                        && c.max_height >= MIN_HOST_HW_ENCODER_HEIGHT
                })
                .cloned()
                .collect();
            matched.sort_by_key(|c| {
                std::cmp::Reverse((
                    c.low_latency,
                    u64::from(c.max_width) * u64::from(c.max_height),
                ))
            });
            matched.truncate(MAX_HEVC_HW_CANDIDATES);
            matched
        }
        Codec::H264 => {
            let has_any_encoder_probe = all.iter().any(|c| c.encoder);
            let mut matched: Vec<CodecCandidate> = all
                .iter()
                .filter(|c| {
                    c.encoder
                        && !c.name.is_empty()
                        && Codec::parse_lossy(&c.codec) == Some(Codec::H264)
                        && (!require_hardware
                            || (c.hardware && !classify_codec_name_is_software(&c.name)))
                })
                .cloned()
                .collect();
            matched.sort_by_key(|c| {
                std::cmp::Reverse((
                    c.hardware && !classify_codec_name_is_software(&c.name),
                    c.low_latency,
                    u64::from(c.max_width) * u64::from(c.max_height),
                ))
            });
            matched.truncate(MAX_H264_NAMED_CANDIDATES);
            if !require_hardware || !has_any_encoder_probe {
                matched.push(CodecCandidate {
                    codec: "h264".to_string(),
                    name: String::new(),
                    hardware: false,
                    low_latency: false,
                    max_width: 3840,
                    max_height: 2160,
                    encoder: true,
                    supports_vbr: true,
                    supports_cbr: true,
                });
            }
            matched
        }
        Codec::Av1 => Vec::new(),
    }
}

/// Pure-Rust VFR closed-loop bitrate controller ported from Kotlin `HostBitrateController.kt`.
///
/// - Scales effective bitrate ceiling proportionally when VFR frame rate drops below 70% target FPS.
/// - Clamps peak encoder overshoot (> 1.35x effective ceiling) back within budget.
/// - Steps bitrate down during consecutive low-motion windows or 1000ms idle periods.
/// - Restores target ceiling on 3+ consecutive rapid burst P-frames, never spiking on IDRs.
#[derive(Debug, Clone)]
pub struct HostBitrateController {
    ceiling_bps: u32,
    effective_ceiling_bps: u32,
    applied_bps: u32,
    fps: u32,
    window_start_ms: u64,
    has_window: bool,
    window_bytes: u64,
    window_frames: u32,
    last_frame_ms: u64,
    has_last_frame: bool,
    consecutive_low_motion_windows: u32,
    consecutive_rapid_burst_frames: u32,
    peak_throttled: bool,
}

impl Default for HostBitrateController {
    fn default() -> Self {
        Self::new(MIN_BITRATE_BPS, 60, 0)
    }
}

impl HostBitrateController {
    #[inline]
    pub fn clamp_ceiling(bps: u32) -> u32 {
        bps.clamp(MIN_BITRATE_BPS, MAX_BITRATE_BPS)
    }

    pub fn new(ceiling_bps: u32, fps: u32, now_ms: u64) -> Self {
        let mut ctrl = Self {
            ceiling_bps: MIN_BITRATE_BPS,
            effective_ceiling_bps: MIN_BITRATE_BPS,
            applied_bps: MIN_BITRATE_BPS,
            fps: 60,
            window_start_ms: 0,
            has_window: false,
            window_bytes: 0,
            window_frames: 0,
            last_frame_ms: 0,
            has_last_frame: false,
            consecutive_low_motion_windows: 0,
            consecutive_rapid_burst_frames: 0,
            peak_throttled: false,
        };
        ctrl.reset(ceiling_bps, fps, now_ms);
        ctrl
    }

    #[cfg(test)]
    pub fn ceiling_bps(&self) -> u32 {
        self.ceiling_bps
    }

    pub fn effective_ceiling_bps(&self) -> u32 {
        self.effective_ceiling_bps
    }

    pub fn applied_bps(&self) -> u32 {
        self.applied_bps
    }

    pub fn reset(&mut self, ceiling_bps: u32, fps: u32, now_ms: u64) -> u32 {
        let clamped = Self::clamp_ceiling(ceiling_bps);
        self.ceiling_bps = clamped;
        self.effective_ceiling_bps = clamped;
        self.applied_bps = clamped;
        self.fps = fps.clamp(10, 120);
        self.reset_window(now_ms);
        self.has_last_frame = false;
        self.last_frame_ms = 0;
        self.consecutive_low_motion_windows = 0;
        self.consecutive_rapid_burst_frames = 0;
        self.peak_throttled = false;
        self.applied_bps
    }

    pub fn set_ceiling(&mut self, new_ceiling_bps: u32, now_ms: u64) -> Option<u32> {
        let clamped = Self::clamp_ceiling(new_ceiling_bps);
        self.ceiling_bps = clamped;
        self.effective_ceiling_bps = clamped;
        self.peak_throttled = false;
        self.consecutive_low_motion_windows = 0;
        self.consecutive_rapid_burst_frames = 0;
        self.reset_window(now_ms);
        if clamped != self.applied_bps {
            self.applied_bps = clamped;
            Some(clamped)
        } else {
            None
        }
    }

    /// An IDR is a decoder-recovery event, not evidence of sustained motion; never spike bitrate.
    pub fn on_idr_requested(&mut self) -> Option<u32> {
        self.consecutive_low_motion_windows = 0;
        self.consecutive_rapid_burst_frames = 0;
        None
    }

    pub fn on_idle_tick(&mut self, now_ms: u64) -> Option<u32> {
        if !self.has_last_frame
            || now_ms.saturating_sub(self.last_frame_ms) < IDLE_TIMEOUT_MS
            || self.peak_throttled
        {
            return None;
        }
        let floor = Self::low_motion_floor_bps(self.ceiling_bps);
        if self.applied_bps <= floor {
            return None;
        }
        let threshold = Self::hysteresis_step(self.applied_bps);
        if self.applied_bps.saturating_sub(floor) >= threshold {
            self.applied_bps = floor;
            self.effective_ceiling_bps = floor;
            self.consecutive_rapid_burst_frames = 0;
            self.reset_window(now_ms);
            return Some(self.applied_bps);
        }
        None
    }

    pub fn on_encoded_frame(
        &mut self,
        size_bytes: usize,
        is_keyframe: bool,
        now_ms: u64,
    ) -> Option<u32> {
        let prev_frame_ms = if self.has_last_frame {
            self.last_frame_ms
        } else {
            now_ms
        };
        let frame_gap_ms = now_ms.saturating_sub(prev_frame_ms);
        self.last_frame_ms = now_ms;
        self.has_last_frame = true;

        if !self.has_window {
            self.reset_window(now_ms);
        }
        self.window_bytes = self.window_bytes.saturating_add(size_bytes as u64);
        self.window_frames = self.window_frames.saturating_add(1);

        let safe_fps = u64::from(self.fps.max(10));
        let max_rapid_gap_ms = (2_000 / safe_fps).max(60);
        let single_frame_burst_threshold = (u64::from(self.ceiling_bps) / (safe_fps * 8)) * 3 / 4;
        if !is_keyframe && (size_bytes as u64) >= single_frame_burst_threshold {
            self.consecutive_rapid_burst_frames = if frame_gap_ms <= max_rapid_gap_ms {
                self.consecutive_rapid_burst_frames.saturating_add(1)
            } else {
                1
            };
        } else if !is_keyframe {
            self.consecutive_rapid_burst_frames = 0;
        }

        if !self.peak_throttled
            && self.applied_bps < self.ceiling_bps
            && self.consecutive_rapid_burst_frames >= MOTION_WAKE_MIN_FRAMES
        {
            self.consecutive_low_motion_windows = 0;
            self.consecutive_rapid_burst_frames = 0;
            self.effective_ceiling_bps = self.ceiling_bps;
            self.applied_bps = self.ceiling_bps;
            self.reset_window(now_ms);
            return Some(self.applied_bps);
        }

        let elapsed_ms = now_ms.saturating_sub(self.window_start_ms);
        if elapsed_ms < WINDOW_MS {
            return None;
        }

        let safe_elapsed_ms = elapsed_ms.max(1);
        let observed_bps = self.window_bytes.saturating_mul(8_000) / safe_elapsed_ms;
        let actual_fps = (f64::from(self.window_frames) * 1_000.0) / (safe_elapsed_ms as f64);
        let vfr_ceiling = self.compute_vfr_effective_ceiling(actual_fps);
        self.effective_ceiling_bps = vfr_ceiling;
        self.reset_window(now_ms);
        self.consecutive_rapid_burst_frames = 0;

        let peak_limit_bps = (f64::from(vfr_ceiling) * PEAK_CEILING_RATIO) as u64;
        let recovery_limit_bps = (f64::from(vfr_ceiling) * RECOVERY_CEILING_RATIO) as u64;
        let low_motion_limit_bps = (f64::from(vfr_ceiling) * LOW_MOTION_TRIGGER_RATIO) as u64;
        let wake_limit_bps = (f64::from(vfr_ceiling) * MOTION_WAKE_RATIO) as u64;

        if observed_bps > peak_limit_bps {
            self.peak_throttled = true;
            self.consecutive_low_motion_windows = 0;
            let min_floor = ((f64::from(vfr_ceiling) * PEAK_CLAMP_FLOOR_RATIO) as u32)
                .max(vfr_ceiling.min(MIN_BITRATE_BPS));
            let scaled = ((f64::from(vfr_ceiling) * f64::from(vfr_ceiling))
                / (observed_bps.max(1) as f64)) as u32;
            let scaled = scaled.clamp(min_floor.min(vfr_ceiling), vfr_ceiling);
            let should_emit =
                if self.applied_bps == self.ceiling_bps || self.applied_bps > vfr_ceiling {
                    scaled < self.applied_bps
                } else {
                    scaled < self.applied_bps
                        && self.applied_bps.saturating_sub(scaled)
                            >= Self::hysteresis_step(self.applied_bps)
                };
            if should_emit {
                self.applied_bps = scaled;
                Some(self.applied_bps)
            } else {
                None
            }
        } else if self.peak_throttled && observed_bps <= recovery_limit_bps {
            self.peak_throttled = false;
            if self.applied_bps < vfr_ceiling {
                let step_up = ((vfr_ceiling - self.applied_bps) / 2).max(500_000);
                let next_bps = vfr_ceiling.min(self.applied_bps.saturating_add(step_up));
                if next_bps != self.applied_bps {
                    self.applied_bps = next_bps;
                    Some(self.applied_bps)
                } else {
                    None
                }
            } else if self.applied_bps > vfr_ceiling
                && self.applied_bps.saturating_sub(vfr_ceiling)
                    >= Self::hysteresis_step(self.applied_bps)
            {
                self.applied_bps = vfr_ceiling;
                Some(self.applied_bps)
            } else {
                None
            }
        } else if !self.peak_throttled && observed_bps < low_motion_limit_bps {
            self.consecutive_low_motion_windows =
                self.consecutive_low_motion_windows.saturating_add(1);
            let target = if self.consecutive_low_motion_windows >= 2 {
                vfr_ceiling.min(Self::low_motion_floor_bps(self.ceiling_bps))
            } else {
                vfr_ceiling
            };
            if target < self.applied_bps
                && self.applied_bps.saturating_sub(target)
                    >= Self::hysteresis_step(self.applied_bps)
            {
                self.applied_bps = target;
                Some(self.applied_bps)
            } else {
                None
            }
        } else if !self.peak_throttled && observed_bps >= wake_limit_bps {
            self.consecutive_low_motion_windows = 0;
            if self.applied_bps < vfr_ceiling
                || (self.applied_bps > vfr_ceiling
                    && self.applied_bps.saturating_sub(vfr_ceiling)
                        >= Self::hysteresis_step(self.applied_bps))
            {
                self.applied_bps = vfr_ceiling;
                Some(self.applied_bps)
            } else {
                None
            }
        } else if !self.peak_throttled
            && self.applied_bps > vfr_ceiling
            && self.applied_bps.saturating_sub(vfr_ceiling)
                >= Self::hysteresis_step(self.applied_bps)
        {
            self.applied_bps = vfr_ceiling;
            Some(self.applied_bps)
        } else {
            None
        }
    }

    fn compute_vfr_effective_ceiling(&self, actual_fps: f64) -> u32 {
        let floor = Self::low_motion_floor_bps(self.ceiling_bps);
        if actual_fps >= f64::from(self.fps) * VFR_LOW_FPS_RATIO {
            return self.ceiling_bps;
        }
        let scale = ((actual_fps / f64::from(self.fps.max(1))) * VFR_HEADROOM_FACTOR)
            .clamp(VFR_MIN_SCALE, 1.0);
        ((f64::from(self.ceiling_bps) * scale) as u32).clamp(floor, self.ceiling_bps)
    }

    fn reset_window(&mut self, now_ms: u64) {
        self.window_start_ms = now_ms;
        self.has_window = true;
        self.window_bytes = 0;
        self.window_frames = 0;
    }

    fn low_motion_floor_bps(ceiling: u32) -> u32 {
        let ratio_floor = (f64::from(ceiling) * LOW_MOTION_TARGET_RATIO) as u32;
        let baseline_min = ceiling.min(1_000_000);
        baseline_min
            .max(ratio_floor)
            .clamp(MIN_BITRATE_BPS.min(ceiling), ceiling)
    }

    fn hysteresis_step(current: u32) -> u32 {
        (current / 10).max(250_000)
    }
}

/// Ensures an Annex-B keyframe contains required parameter sets, prepending cached CSD if absent.
///
/// For HEVC, requires `vps` only when the cached CSD itself carries a VPS so OEM encoders that
/// omit VPS do not trigger duplicate SPS/PPS prepending on every keyframe.
pub fn prepend_csd_if_missing(frame: Vec<u8>, csd: Option<&[u8]>, codec: Codec) -> Vec<u8> {
    let Some(csd_bytes) = csd.filter(|b| !b.is_empty()) else {
        return frame;
    };
    let already_has_ps = match codec {
        Codec::H264 => inspect_annexb(&frame).has_csd(),
        Codec::Hevc => {
            let f = inspect_hevc_annexb(&frame);
            if f.sps.is_none() || f.pps.is_none() {
                false
            } else {
                let csd_has_vps = inspect_hevc_annexb(csd_bytes).vps.is_some();
                !csd_has_vps || f.vps.is_some()
            }
        }
        Codec::Av1 => true,
    };
    if already_has_ps {
        return frame;
    }
    let mut out = Vec::with_capacity(csd_bytes.len() + frame.len());
    out.extend_from_slice(csd_bytes);
    out.extend_from_slice(&frame);
    out
}

/// Converts a `CLOCK_MONOTONIC` encoder buffer PTS into a clamped negative lag offset relative to
/// `mono_now_us`, preserving VFR pacing while rejecting uninitialized or skewed timestamps.
#[inline]
pub fn compute_safe_pts_delta_us(pts_us: i64, mono_now_us: i64) -> i64 {
    if pts_us <= 0 || mono_now_us <= 0 {
        return 0;
    }
    let delta = pts_us.saturating_sub(mono_now_us);
    if (-MAX_PTS_LAG_US..=0).contains(&delta) {
        delta
    } else {
        0
    }
}
