#![cfg_attr(not(target_os = "android"), allow(dead_code))]
#[cfg(target_os = "android")]
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
#[cfg(target_os = "android")]
use std::sync::{Arc, Condvar, Mutex};
#[cfg(target_os = "android")]
use std::time::{Duration, Instant};

use rc_encode::Codec;
use rc_types::FrameKind;

#[cfg(target_os = "android")]
use super::{sys, DecoderCounters};
use crate::annexb::{
    h264_sps_dimensions, hevc_sps_dimensions, inspect_annexb, inspect_av1_obus, inspect_hevc_annexb,
};

#[cfg(target_os = "android")]
unsafe fn read_output_format_dimensions(codec: *mut sys::AMediaCodec) -> Option<(u32, u32)> {
    use std::ffi::c_char;
    let fmt = sys::AMediaCodec_getOutputFormat(codec);
    if fmt.is_null() {
        return None;
    }
    let mut left = 0i32;
    let mut right = 0i32;
    let mut top = 0i32;
    let mut bottom = 0i32;
    let has_crop =
        sys::AMediaFormat_getInt32(fmt, b"crop-left\0".as_ptr() as *const c_char, &mut left)
            && sys::AMediaFormat_getInt32(
                fmt,
                b"crop-right\0".as_ptr() as *const c_char,
                &mut right,
            )
            && sys::AMediaFormat_getInt32(fmt, b"crop-top\0".as_ptr() as *const c_char, &mut top)
            && sys::AMediaFormat_getInt32(
                fmt,
                b"crop-bottom\0".as_ptr() as *const c_char,
                &mut bottom,
            );
    let dims = if has_crop && right >= left && bottom >= top {
        let w = (right - left + 1) as u32;
        let h = (bottom - top + 1) as u32;
        (w >= 2 && h >= 2).then_some((w, h))
    } else {
        let mut w = 0i32;
        let mut h = 0i32;
        if sys::AMediaFormat_getInt32(fmt, b"width\0".as_ptr() as *const c_char, &mut w)
            && sys::AMediaFormat_getInt32(fmt, b"height\0".as_ptr() as *const c_char, &mut h)
            && w >= 2
            && h >= 2
        {
            Some((w as u32, h as u32))
        } else {
            None
        }
    };
    let _ = sys::AMediaFormat_delete(fmt);
    dims
}

#[inline]
pub(super) fn pack_dimensions(w: u32, h: u32) -> u64 {
    (u64::from(w) << 32) | u64::from(h)
}

#[inline]
fn unpack_dimensions(packed: u64) -> Option<(u32, u32)> {
    if packed == 0 {
        return None;
    }
    let w = (packed >> 32) as u32;
    let h = (packed & 0xFFFF_FFFF) as u32;
    (w >= 2 && h >= 2).then_some((w, h))
}

pub(super) struct DecoderStreamState {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) codec_kind: Codec,
    last_vps: Option<Vec<u8>>,
    last_sps: Option<Vec<u8>>,
    last_pps: Option<Vec<u8>>,
    last_av1_seq: Option<Vec<u8>>,
}

pub(super) struct ParsedFrameMeta {
    pub(super) has_payload: bool,
    pub(super) is_idr: bool,
    pub(super) csd_changed: bool,
    pub(super) h264_csd: Option<(Vec<u8>, Vec<u8>)>,
    pub(super) hevc_csd0: Option<Vec<u8>>,
}

impl DecoderStreamState {
    pub(super) fn new(width: u32, height: u32, codec_kind: Codec) -> Self {
        Self {
            width: width.max(2),
            height: height.max(2),
            codec_kind,
            last_vps: None,
            last_sps: None,
            last_pps: None,
            last_av1_seq: None,
        }
    }

    pub(super) fn apply_output_format_packed(&mut self, packed: u64) -> bool {
        if let Some((w, h)) = unpack_dimensions(packed) {
            if w != self.width || h != self.height {
                self.width = w;
                self.height = h;
                return true;
            }
        }
        false
    }

    pub(super) fn inspect_packet(&mut self, data: &[u8], kind: FrameKind) -> ParsedFrameMeta {
        let mut is_idr = kind == FrameKind::Idr;
        let mut h264_csd: Option<(Vec<u8>, Vec<u8>)> = None;
        let mut hevc_csd0: Option<Vec<u8>> = None;
        let mut csd_changed = false;

        match self.codec_kind {
            Codec::H264 => {
                let info = inspect_annexb(data);
                if !info.has_vcl && !info.has_csd() {
                    return ParsedFrameMeta {
                        has_payload: false,
                        is_idr,
                        csd_changed: false,
                        h264_csd: None,
                        hevc_csd0: None,
                    };
                }
                is_idr = is_idr || info.has_idr;
                let sps_changed = info
                    .sps
                    .as_ref()
                    .is_some_and(|s| self.last_sps.as_ref() != Some(s));
                let pps_changed = info
                    .pps
                    .as_ref()
                    .is_some_and(|p| self.last_pps.as_ref() != Some(p));
                csd_changed = sps_changed || pps_changed;
                if let Some(sps) = info.sps {
                    if let Some((w, h)) = h264_sps_dimensions(&sps) {
                        self.width = w;
                        self.height = h;
                    }
                    self.last_sps = Some(sps);
                }
                if let Some(pps) = info.pps {
                    self.last_pps = Some(pps);
                }
                if let (Some(sps), Some(pps)) = (self.last_sps.clone(), self.last_pps.clone()) {
                    h264_csd = Some((sps, pps));
                }
            }
            Codec::Hevc => {
                let info = inspect_hevc_annexb(data);
                if !info.has_vcl && !info.has_csd() {
                    return ParsedFrameMeta {
                        has_payload: false,
                        is_idr,
                        csd_changed: false,
                        h264_csd: None,
                        hevc_csd0: None,
                    };
                }
                is_idr = is_idr || info.has_idr;
                let vps_changed = info
                    .vps
                    .as_ref()
                    .is_some_and(|v| self.last_vps.as_ref() != Some(v));
                let sps_changed = info
                    .sps
                    .as_ref()
                    .is_some_and(|s| self.last_sps.as_ref() != Some(s));
                let pps_changed = info
                    .pps
                    .as_ref()
                    .is_some_and(|p| self.last_pps.as_ref() != Some(p));
                csd_changed = vps_changed || sps_changed || pps_changed;
                if let Some(vps) = info.vps {
                    self.last_vps = Some(vps);
                }
                if let Some(sps) = info.sps {
                    if let Some((w, h)) = hevc_sps_dimensions(&sps) {
                        self.width = w;
                        self.height = h;
                    }
                    self.last_sps = Some(sps);
                }
                if let Some(pps) = info.pps {
                    self.last_pps = Some(pps);
                }
                if let (Some(vps), Some(sps), Some(pps)) =
                    (&self.last_vps, &self.last_sps, &self.last_pps)
                {
                    let mut combined = Vec::with_capacity(vps.len() + sps.len() + pps.len());
                    combined.extend_from_slice(vps);
                    combined.extend_from_slice(sps);
                    combined.extend_from_slice(pps);
                    hevc_csd0 = Some(combined);
                }
            }
            Codec::Av1 => {
                if data.is_empty() {
                    return ParsedFrameMeta {
                        has_payload: false,
                        is_idr,
                        csd_changed: false,
                        h264_csd: None,
                        hevc_csd0: None,
                    };
                }
                let info = inspect_av1_obus(data);
                if !info.has_frame && info.sequence_header.is_none() {
                    return ParsedFrameMeta {
                        has_payload: false,
                        is_idr,
                        csd_changed: false,
                        h264_csd: None,
                        hevc_csd0: None,
                    };
                }
                if let Some(seq) = info.sequence_header {
                    csd_changed = self.last_av1_seq.as_ref() != Some(&seq);
                    if let Some((w, h)) = info.dimensions {
                        self.width = w;
                        self.height = h;
                    }
                    self.last_av1_seq = Some(seq);
                }
            }
        }

        ParsedFrameMeta {
            has_payload: true,
            is_idr,
            csd_changed,
            h264_csd,
            hevc_csd0,
        }
    }
}

/// Active output drain poll budget (~3ms per `AMediaCodec_dequeueOutputBuffer` wait):
/// - Before the first frame renders on a newly configured decoder, allow up to ~1200ms so cold-start
///   hardware decode + `INFO_OUTPUT_FORMAT_CHANGED` on 2K/4K streams never strands frame #1 on static screens;
/// - Once frame #1 has rendered, return to the low-power ~60ms steady-state drain window.
pub(super) const DRAINER_COLD_START_POLLS: u32 = 400;
pub(super) const DRAINER_STEADY_POLLS: u32 = 20;

pub(super) const fn drainer_active_poll_budget(first_rendered: bool) -> u32 {
    if first_rendered {
        DRAINER_STEADY_POLLS
    } else {
        DRAINER_COLD_START_POLLS
    }
}

/// Dedicated background output drainer for `AMediaCodec`.
/// Immediately releases the newest decoded frame onto `ANativeWindow` as soon as hardware
/// decoding completes, preventing 1-frame pipeline lag and stranded final frames on static screens,
/// while sleeping at 0% CPU when idle and joining cleanly before `flush`/`stop`/`delete`.
#[cfg(target_os = "android")]
pub(super) struct CodecOutputDrainer {
    stop: Arc<AtomicBool>,
    wake: Arc<(Mutex<u64>, Condvar)>,
    render_notify: Arc<(Mutex<u64>, Condvar)>,
    fatal_error: Arc<AtomicI32>,
    output_size: Arc<AtomicU64>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "android")]
impl CodecOutputDrainer {
    pub(super) fn spawn(codec: *mut sys::AMediaCodec, counters: DecoderCounters) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let wake = Arc::new((Mutex::new(0u64), Condvar::new()));
        let render_notify = Arc::new((Mutex::new(0u64), Condvar::new()));
        let fatal_error = Arc::new(AtomicI32::new(0));
        let output_size = Arc::new(AtomicU64::new(0));
        let stop_bg = Arc::clone(&stop);
        let wake_bg = Arc::clone(&wake);
        let render_bg = Arc::clone(&render_notify);
        let fatal_bg = Arc::clone(&fatal_error);
        let size_bg = Arc::clone(&output_size);
        let codec_addr = codec as usize;

        let handle = std::thread::Builder::new()
            .name("rc-avc-drain".to_string())
            .spawn(move || {
                let codec_ptr = codec_addr as *mut sys::AMediaCodec;
                let mut seen_seq = 0u64;
                let mut idle_polls_left = 0u32;
                let mut first_rendered = false;
                let mut info = sys::AMediaCodecBufferInfo::default();

                while !stop_bg.load(Ordering::Acquire) {
                    if idle_polls_left == 0 {
                        let (lock, cvar) = &*wake_bg;
                        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        let guard = cvar
                            .wait_while(guard, |seq| {
                                *seq == seen_seq && !stop_bg.load(Ordering::Acquire)
                            })
                            .unwrap_or_else(|e| e.into_inner());
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        seen_seq = *guard;
                        idle_polls_left = drainer_active_poll_budget(first_rendered);
                    }

                    let idx = unsafe {
                        sys::AMediaCodec_dequeueOutputBuffer(codec_ptr, &mut info, 3_000)
                    };
                    if idx >= 0 {
                        let mut newest_idx: Option<usize> = None;
                        let mut dropped = 0u64;

                        if info.size > 0 {
                            newest_idx = Some(idx as usize);
                        } else {
                            unsafe {
                                let _ = sys::AMediaCodec_releaseOutputBuffer(
                                    codec_ptr,
                                    idx as usize,
                                    false,
                                );
                            }
                        }

                        // Drain any additional ready buffers non-blockingly so only the freshest frame renders
                        loop {
                            let next_idx = unsafe {
                                sys::AMediaCodec_dequeueOutputBuffer(codec_ptr, &mut info, 0)
                            };
                            if next_idx >= 0 {
                                let u_idx = next_idx as usize;
                                if info.size > 0 {
                                    if let Some(prev) = newest_idx.replace(u_idx) {
                                        unsafe {
                                            let _ = sys::AMediaCodec_releaseOutputBuffer(
                                                codec_ptr, prev, false,
                                            );
                                        }
                                        dropped += 1;
                                    }
                                } else {
                                    unsafe {
                                        let _ = sys::AMediaCodec_releaseOutputBuffer(
                                            codec_ptr, u_idx, false,
                                        );
                                    }
                                }
                            } else if next_idx == sys::AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED {
                                if let Some((w, h)) =
                                    unsafe { read_output_format_dimensions(codec_ptr) }
                                {
                                    size_bg.store(pack_dimensions(w, h), Ordering::Release);
                                }
                                continue;
                            } else if next_idx == sys::AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED {
                                continue;
                            } else {
                                break;
                            }
                        }

                        if dropped > 0 {
                            counters.add_dropped(dropped);
                        }
                        if let Some(render_idx) = newest_idx {
                            unsafe {
                                let _ = sys::AMediaCodec_releaseOutputBuffer(
                                    codec_ptr, render_idx, true,
                                );
                            }
                            first_rendered = true;
                            counters.add_rendered();
                            let (r_lock, r_cvar) = &*render_bg;
                            let mut r_seq = r_lock.lock().unwrap_or_else(|e| e.into_inner());
                            *r_seq = counters.rendered();
                            drop(r_seq);
                            r_cvar.notify_all();
                        }

                        let cur_seq = *wake_bg.0.lock().unwrap_or_else(|e| e.into_inner());
                        let budget = drainer_active_poll_budget(first_rendered);
                        if cur_seq != seen_seq {
                            seen_seq = cur_seq;
                            idle_polls_left = budget;
                        } else {
                            idle_polls_left = idle_polls_left.min(budget).max(6);
                        }
                    } else if idx == sys::AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED {
                        if let Some((w, h)) = unsafe { read_output_format_dimensions(codec_ptr) } {
                            size_bg.store(pack_dimensions(w, h), Ordering::Release);
                        }
                        continue;
                    } else if idx == sys::AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED {
                        continue;
                    } else if idx < 0 && idx != sys::AMEDIACODEC_INFO_TRY_AGAIN_LATER {
                        let code = i32::try_from(idx).unwrap_or(-10000);
                        fatal_bg.store(code, Ordering::Release);
                        let (r_lock, r_cvar) = &*render_bg;
                        let _g = r_lock.lock().unwrap_or_else(|e| e.into_inner());
                        drop(_g);
                        r_cvar.notify_all();
                        break;
                    } else {
                        let cur_seq = *wake_bg.0.lock().unwrap_or_else(|e| e.into_inner());
                        if cur_seq != seen_seq {
                            seen_seq = cur_seq;
                            idle_polls_left = drainer_active_poll_budget(first_rendered);
                        } else {
                            idle_polls_left = idle_polls_left.saturating_sub(1);
                        }
                    }
                }
            })
            .ok();

        Self {
            stop,
            wake,
            render_notify,
            fatal_error,
            output_size,
            handle,
        }
    }

    #[inline]
    pub(super) fn take_output_size(&self) -> u64 {
        self.output_size.swap(0, Ordering::AcqRel)
    }

    #[inline]
    pub(super) fn take_fatal_error(&self) -> Option<i32> {
        let rc = self.fatal_error.swap(0, Ordering::AcqRel);
        (rc != 0).then_some(rc)
    }

    /// 仅用于低频 IDR 帧确认：在严格有界的 `timeout` 内等待渲染线程实际输出一帧（或立即捕获致命输出错误）。
    pub(super) fn wait_for_render_or_error(
        &self,
        prev_rendered: u64,
        timeout: Duration,
    ) -> std::result::Result<bool, i32> {
        if self.handle.is_none() {
            return Ok(false);
        }
        let rc = self.fatal_error.load(Ordering::Acquire);
        if rc != 0 {
            self.fatal_error.store(0, Ordering::Release);
            return Err(rc);
        }
        let deadline = Instant::now() + timeout;
        let (lock, cvar) = &*self.render_notify;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let err_rc = self.fatal_error.load(Ordering::Acquire);
            if err_rc != 0 {
                self.fatal_error.store(0, Ordering::Release);
                return Err(err_rc);
            }
            if *guard > prev_rendered {
                return Ok(true);
            }
            if self.stop.load(Ordering::Acquire) {
                return Ok(false);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            let (next_guard, wait_res) = cvar
                .wait_timeout(guard, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
            if wait_res.timed_out() {
                let err_rc = self.fatal_error.load(Ordering::Acquire);
                if err_rc != 0 {
                    self.fatal_error.store(0, Ordering::Release);
                    return Err(err_rc);
                }
                return Ok(*guard > prev_rendered);
            }
        }
    }

    #[inline]
    pub(super) fn notify_input_queued(&self) {
        let (lock, cvar) = &*self.wake;
        let mut seq = lock.lock().unwrap_or_else(|e| e.into_inner());
        *seq = seq.wrapping_add(1);
        drop(seq);
        cvar.notify_one();
    }

    pub(super) fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Release);
        {
            // Synchronize with `wait_while` under `wake.0` so `notify_all()` can never be lost
            // between the worker observing `stop == false` and parking on the condvar.
            let _guard = self.wake.0.lock().unwrap_or_else(|e| e.into_inner());
        }
        self.wake.1.notify_all();
        {
            let _guard = self
                .render_notify
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner());
        }
        self.render_notify.1.notify_all();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(target_os = "android")]
impl Drop for CodecOutputDrainer {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}
