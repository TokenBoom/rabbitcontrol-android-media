//! Android NDK `AMediaCodec` input acquisition, leak-free buffer-capacity recovery,
//! and safe flush/error lifecycle helpers for `AndroidSurfaceDecoder`.

use std::sync::atomic::Ordering;
use std::time::Instant;

use rc_decode::DecodeOutput;
use rc_encode::Codec;
use rc_types::{Result, Timestamp};

use super::input_policy::{
    compute_next_max_input_size, dequeue_input_with_policy, emit_diag_event_throttled,
    observe_input_dequeue_us, record_input_buffer_too_small, record_input_dequeue_error,
    record_input_dequeue_retries, record_input_dequeue_timeout, record_need_keyframe_return,
    InputDequeueOutcome, IDR_DEQUEUE_SLICES_US, IDR_POST_FLUSH_SLICES_US,
    P_FRAME_DEQUEUE_SLICES_US, SLOW_DEQUEUE_LOG_THRESHOLD_US, THROTTLE_ERROR, THROTTLE_SLOW,
    THROTTLE_TIMEOUT, THROTTLE_TOO_SMALL,
};
use super::stream::CodecOutputDrainer;
use super::{sys, AndroidSurfaceDecoder, DIAG_DECODED, DIAG_DROPPED, DIAG_RENDERED};

impl AndroidSurfaceDecoder {
    #[inline]
    pub(super) fn return_need_keyframe(&mut self) -> Result<DecodeOutput> {
        record_need_keyframe_return();
        Ok(DecodeOutput::NeedKeyframe)
    }

    /// Safely flushes `AMediaCodec` with drainer stop/join synchronization.
    /// Returns `true` only if `AMediaCodec_flush` succeeded and the codec remains live;
    /// on failure releases the broken codec instance (`self.codec = null`) and returns `false`.
    pub(super) fn flush_codec_internal(&mut self) -> bool {
        self.needs_keyframe = true;
        if self.codec.is_null() {
            return false;
        }
        if let Some(mut d) = self.drainer.take() {
            d.stop_and_join();
        }
        let res = unsafe { sys::AMediaCodec_flush(self.codec) };
        if res == sys::AMEDIA_OK {
            self.drainer = Some(CodecOutputDrainer::spawn(self.codec));
            true
        } else {
            self.release_codec();
            false
        }
    }

    pub(super) fn configure_with_csd(
        &mut self,
        window_ptr: *mut sys::ANativeWindow,
        h264_csd: Option<&(Vec<u8>, Vec<u8>)>,
        hevc_csd0: Option<&[u8]>,
    ) -> std::result::Result<bool, String> {
        match self.stream.codec_kind {
            Codec::H264 => {
                if let Some((sps, pps)) = h264_csd {
                    self.configure_codec(window_ptr, Some(sps), Some(pps))?;
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            Codec::Hevc => {
                if let Some(csd0) = hevc_csd0 {
                    self.configure_codec(window_ptr, Some(csd0), None)?;
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            Codec::Av1 => {
                self.configure_codec(window_ptr, None, None)?;
                Ok(true)
            }
        }
    }

    #[inline]
    fn elapsed_us(start: Instant) -> u64 {
        u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    fn dequeue_input_slot(&mut self, slices_us: &[i64]) -> InputDequeueOutcome {
        let codec = self.codec;
        let drainer = self.drainer.as_ref();
        dequeue_input_with_policy(
            slices_us,
            |timeout_us| unsafe { sys::AMediaCodec_dequeueInputBuffer(codec, timeout_us) },
            || {
                if let Some(d) = drainer {
                    d.notify_input_queued();
                }
            },
        )
    }

    /// Acquires an `AMediaCodec` input buffer using bounded retry slices, handles negative errors
    /// and oversized frames without leaking buffer slots, and submits the access unit.
    pub(super) fn submit_packet_to_codec(
        &mut self,
        window_ptr: *mut sys::ANativeWindow,
        data: &[u8],
        is_idr: bool,
        h264_csd: Option<&(Vec<u8>, Vec<u8>)>,
        hevc_csd0: Option<&[u8]>,
        deadline_ts: Timestamp,
    ) -> Result<DecodeOutput> {
        let mut reconfigured_once = false;

        loop {
            let dequeue_start = Instant::now();
            let slices = if is_idr {
                IDR_DEQUEUE_SLICES_US
            } else {
                P_FRAME_DEQUEUE_SLICES_US
            };
            let outcome = self.dequeue_input_slot(slices);

            let (in_idx, total_retries, wait_us) = match outcome {
                InputDequeueOutcome::Acquired { index, retries } => {
                    (index, retries, Self::elapsed_us(dequeue_start))
                }
                InputDequeueOutcome::CodecError { code, retries } => {
                    let wait_us = Self::elapsed_us(dequeue_start);
                    observe_input_dequeue_us(wait_us);
                    record_input_dequeue_retries(u64::from(retries));
                    record_input_dequeue_error();
                    DIAG_DROPPED.fetch_add(1, Ordering::Relaxed);
                    let codec_str = self.stream.codec_kind.as_str();
                    emit_diag_event_throttled(&THROTTLE_ERROR, || {
                        format!(
                            "ndk_decode event=input_dequeue_error codec={codec_str} is_idr={is_idr} code={code} retries={retries} wait_us={wait_us}"
                        )
                    });
                    self.release_codec();
                    self.needs_keyframe = true;
                    return self.return_need_keyframe();
                }
                InputDequeueOutcome::TimedOut {
                    retries: first_retries,
                } if is_idr => {
                    if !self.flush_codec_internal() {
                        let wait_us = Self::elapsed_us(dequeue_start);
                        observe_input_dequeue_us(wait_us);
                        record_input_dequeue_retries(u64::from(first_retries));
                        record_input_dequeue_error();
                        DIAG_DROPPED.fetch_add(1, Ordering::Relaxed);
                        let codec_str = self.stream.codec_kind.as_str();
                        emit_diag_event_throttled(&THROTTLE_ERROR, || {
                            format!(
                                "ndk_decode event=idr_flush_error codec={codec_str} retries={first_retries} wait_us={wait_us}"
                            )
                        });
                        return self.return_need_keyframe();
                    }
                    match self.dequeue_input_slot(IDR_POST_FLUSH_SLICES_US) {
                        InputDequeueOutcome::Acquired {
                            index,
                            retries: post_retries,
                        } => (
                            index,
                            first_retries.saturating_add(post_retries),
                            Self::elapsed_us(dequeue_start),
                        ),
                        InputDequeueOutcome::CodecError {
                            code,
                            retries: post_retries,
                        } => {
                            let wait_us = Self::elapsed_us(dequeue_start);
                            let total = first_retries.saturating_add(post_retries);
                            observe_input_dequeue_us(wait_us);
                            record_input_dequeue_retries(u64::from(total));
                            record_input_dequeue_error();
                            DIAG_DROPPED.fetch_add(1, Ordering::Relaxed);
                            let codec_str = self.stream.codec_kind.as_str();
                            emit_diag_event_throttled(&THROTTLE_ERROR, || {
                                format!(
                                    "ndk_decode event=input_dequeue_error_post_flush codec={codec_str} code={code} retries={total} wait_us={wait_us}"
                                )
                            });
                            self.release_codec();
                            self.needs_keyframe = true;
                            return self.return_need_keyframe();
                        }
                        InputDequeueOutcome::TimedOut {
                            retries: post_retries,
                        } => {
                            let wait_us = Self::elapsed_us(dequeue_start);
                            let total = first_retries.saturating_add(post_retries);
                            observe_input_dequeue_us(wait_us);
                            record_input_dequeue_retries(u64::from(total));
                            record_input_dequeue_timeout();
                            DIAG_DROPPED.fetch_add(1, Ordering::Relaxed);
                            let codec_str = self.stream.codec_kind.as_str();
                            emit_diag_event_throttled(&THROTTLE_TIMEOUT, || {
                                format!(
                                    "ndk_decode event=input_dequeue_timeout codec={codec_str} is_idr=true flushed=true retries={total} wait_us={wait_us} dec={} ren={} drop={}",
                                    DIAG_DECODED.load(Ordering::Relaxed),
                                    DIAG_RENDERED.load(Ordering::Relaxed),
                                    DIAG_DROPPED.load(Ordering::Relaxed),
                                )
                            });
                            return self.return_need_keyframe();
                        }
                    }
                }
                InputDequeueOutcome::TimedOut { retries } => {
                    let wait_us = Self::elapsed_us(dequeue_start);
                    observe_input_dequeue_us(wait_us);
                    record_input_dequeue_retries(u64::from(retries));
                    record_input_dequeue_timeout();
                    DIAG_DROPPED.fetch_add(1, Ordering::Relaxed);
                    let codec_str = self.stream.codec_kind.as_str();
                    emit_diag_event_throttled(&THROTTLE_TIMEOUT, || {
                        format!(
                            "ndk_decode event=input_dequeue_timeout codec={codec_str} is_idr=false retries={retries} wait_us={wait_us} dec={} ren={} drop={}",
                            DIAG_DECODED.load(Ordering::Relaxed),
                            DIAG_RENDERED.load(Ordering::Relaxed),
                            DIAG_DROPPED.load(Ordering::Relaxed),
                        )
                    });
                    self.needs_keyframe = true;
                    return self.return_need_keyframe();
                }
            };

            observe_input_dequeue_us(wait_us);
            record_input_dequeue_retries(u64::from(total_retries));
            if wait_us >= SLOW_DEQUEUE_LOG_THRESHOLD_US {
                let codec_str = self.stream.codec_kind.as_str();
                emit_diag_event_throttled(&THROTTLE_SLOW, || {
                    format!(
                        "ndk_decode event=input_dequeue_slow codec={codec_str} is_idr={is_idr} retries={total_retries} wait_us={wait_us} dec={} ren={}",
                        DIAG_DECODED.load(Ordering::Relaxed),
                        DIAG_RENDERED.load(Ordering::Relaxed),
                    )
                });
            }

            let mut cap = 0usize;
            let buf_ptr = unsafe { sys::AMediaCodec_getInputBuffer(self.codec, in_idx, &mut cap) };
            if buf_ptr.is_null() {
                record_input_buffer_too_small();
                DIAG_DROPPED.fetch_add(1, Ordering::Relaxed);
                let codec_str = self.stream.codec_kind.as_str();
                emit_diag_event_throttled(&THROTTLE_TOO_SMALL, || {
                    format!(
                        "ndk_decode event=input_buffer_null codec={codec_str} is_idr={is_idr} data_len={} cap={cap}",
                        data.len()
                    )
                });
                self.release_codec();
                self.needs_keyframe = true;
                return self.return_need_keyframe();
            }

            if cap < data.len() {
                record_input_buffer_too_small();
                let codec_str = self.stream.codec_kind.as_str();
                emit_diag_event_throttled(&THROTTLE_TOO_SMALL, || {
                    format!(
                        "ndk_decode event=input_buffer_too_small codec={codec_str} is_idr={is_idr} data_len={} cap={cap} hint={}",
                        data.len(),
                        self.min_input_buffer_bytes
                    )
                });
                if !reconfigured_once {
                    if let Some(next_hint) =
                        compute_next_max_input_size(self.min_input_buffer_bytes, data.len())
                    {
                        self.min_input_buffer_bytes = next_hint;
                        if is_idr {
                            reconfigured_once = true;
                            match self.configure_with_csd(window_ptr, h264_csd, hevc_csd0) {
                                Ok(true) => continue,
                                Ok(false) => {
                                    self.release_codec();
                                    self.needs_keyframe = true;
                                    DIAG_DROPPED.fetch_add(1, Ordering::Relaxed);
                                    return self.return_need_keyframe();
                                }
                                Err(err) => {
                                    // Non-fatal: `configure_codec` already released the previous instance;
                                    // keep `rc-ctrl-decode` alive so a subsequent IDR can rebuild cleanly.
                                    record_input_dequeue_error();
                                    DIAG_DROPPED.fetch_add(1, Ordering::Relaxed);
                                    emit_diag_event_throttled(&THROTTLE_ERROR, || {
                                        format!(
                                            "ndk_decode event=idr_reconfigure_failed codec={codec_str} hint={next_hint} err={err}"
                                        )
                                    });
                                    self.needs_keyframe = true;
                                    return self.return_need_keyframe();
                                }
                            }
                        } else {
                            // Release immediately so `in_idx` is never leaked and the next IDR
                            // rebuilds with the bumped `min_input_buffer_bytes`.
                            self.release_codec();
                            self.needs_keyframe = true;
                            DIAG_DROPPED.fetch_add(1, Ordering::Relaxed);
                            return self.return_need_keyframe();
                        }
                    }
                }
                // Frame exceeds 4 MiB cap or OEM ignored `max-input-size` after reconfigure:
                // flush returns all dequeued buffers cleanly per NDK spec (and releases on error).
                let _ = self.flush_codec_internal();
                DIAG_DROPPED.fetch_add(1, Ordering::Relaxed);
                return self.return_need_keyframe();
            }

            unsafe {
                std::ptr::copy_nonoverlapping(data.as_ptr(), buf_ptr, data.len());
            }
            let pts = self.pts_counter.saturating_mul(8_333);
            self.pts_counter = self.pts_counter.wrapping_add(1);
            let flags = if is_idr {
                sys::AMEDIACODEC_BUFFER_FLAG_KEY_FRAME
            } else {
                0
            };

            let q_res = unsafe {
                sys::AMediaCodec_queueInputBuffer(self.codec, in_idx, 0, data.len(), pts, flags)
            };
            if q_res != sys::AMEDIA_OK {
                record_input_dequeue_error();
                DIAG_DROPPED.fetch_add(1, Ordering::Relaxed);
                let codec_str = self.stream.codec_kind.as_str();
                emit_diag_event_throttled(&THROTTLE_ERROR, || {
                    format!(
                        "ndk_decode event=queue_input_error codec={codec_str} is_idr={is_idr} code={q_res} data_len={}",
                        data.len()
                    )
                });
                self.release_codec();
                self.needs_keyframe = true;
                return self.return_need_keyframe();
            }

            if is_idr {
                self.needs_keyframe = false;
            }
            DIAG_DECODED.fetch_add(1, Ordering::Relaxed);
            if let Some(ref d) = self.drainer {
                d.notify_input_queued();
            }
            return Ok(DecodeOutput::Frame(self.dummy_frame(deadline_ts)));
        }
    }
}
