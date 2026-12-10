#![cfg_attr(not(target_os = "android"), allow(dead_code))]
//! Android NDK `AMediaCodec_createInputSurface()` hardware host encoder subsystem.
//!
//! Architecture split:
//! - [`config`]: pure cross-platform SoC fallback tiers, hardware-only HEVC candidate selection,
//!   VFR closed-loop bitrate controller, CSD prepending, and PTS delta clamping.
//! - [`surface`]: leaf-locked `ANativeWindow` handoff slot, lock-free atomic encoder
//!   control, IDR throttling, and diagnostics.
//! - `ndk` (`#[cfg(target_os = "android")]`): single-owner `AMediaCodec` worker thread
//!   and `rc_encode::Encoder` implementation.

use std::time::Duration;

use rc_capture::CapturedFrame;
use rc_encode::{Codec, EncodedFrame};
use rc_types::{Error, FrameKind, Result};

use crate::host_android::{AndroidEncodedPacket, NativeEncoderFailedSentinel};

pub mod config;
#[cfg(target_os = "android")]
pub mod ndk;
pub mod surface;

/// Shared frame-unwrapping & fatal-sentinel handling for `AndroidNdkHostEncoder::encode`.
///
/// - When [`NativeEncoderFailedSentinel`] arrives:
///   - For non-H.264 (HEVC): returns non-fatal `Error::Timeout(16ms)` so 15 paced ticks (~240ms)
///     reliably trip `host_bridge::check_encode_overload_fallback()` back to H.264.
///   - For H.264: returns fatal `Error::Encoder(...)` (`is_fatal() == true`) so the dead pipeline
///     tears down cleanly instead of black-screening forever.
/// - Otherwise extracts [`AndroidEncodedPacket`] emitted by `rc-host-ndk-enc`.
pub(crate) fn encode_native_frame_payload(
    codec: Codec,
    frame: &CapturedFrame,
) -> Result<EncodedFrame> {
    if frame
        .resource_guard
        .as_ref()
        .is_some_and(|g| g.is::<NativeEncoderFailedSentinel>())
    {
        if codec != Codec::H264 {
            return Err(Error::Timeout(Duration::from_millis(16)));
        }
        return Err(Error::Encoder(
            "native H.264 AMediaCodec host encoder failed fatally".to_string(),
        ));
    }
    let Some(pkt) = frame
        .resource_guard
        .as_ref()
        .and_then(|g| g.downcast_ref::<AndroidEncodedPacket>())
    else {
        return Err(Error::Encoder(
            "missing AndroidEncodedPacket on native host frame".to_string(),
        ));
    };
    Ok(EncodedFrame {
        data: pkt.data.clone(),
        kind: if pkt.is_keyframe {
            FrameKind::Idr
        } else {
            FrameKind::P
        },
        is_keyframe: pkt.is_keyframe,
        encode_done_ts: frame.timestamp,
    })
}

#[cfg(test)]
mod tests;
