//! Android MediaCodec 能力筛选与真实加速依据快照（纯跨平台逻辑）。

use rc_encode::Codec;
use rc_pipeline::{
    classify_backend_acceleration, ChromaSubsampling, CodecAccelerationEvidence, CodecCapability,
    CodecDirection, CodecEvidence, CodecEvidenceSnapshot, CodecRestrictionReason,
    CodecSupportState, LatencyTier,
};

use super::CodecCandidate;

const MIN_HOST_HW_ENCODER_WIDTH: u32 = 640;
const MIN_HOST_HW_ENCODER_HEIGHT: u32 = 480;

/// 判断 Android MediaCodec 组件名是否属于已知 CPU 软件编解码器（如 `c2.android.*` / `OMX.google.*`）。
pub fn classify_codec_name_is_software(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    lower.contains("c2.google.")
        || classify_backend_acceleration(&lower, None) == CodecAccelerationEvidence::Software
}

/// 判断 Android MediaCodec 候选是否为带非空组件名的有效硬件实现（排除空名与已知 CPU 软件实现）。
pub(crate) fn is_named_hardware(c: &CodecCandidate) -> bool {
    c.hardware && !c.name.is_empty() && !classify_codec_name_is_software(&c.name)
}

#[cfg(test)]
pub fn select_decoder_candidates(
    codec_kind: Codec,
    all: &[CodecCandidate],
    prefer_hardware: bool,
) -> Vec<CodecCandidate> {
    select_decoder_candidates_for_attempt(codec_kind, all, prefer_hardware, false)
}

/// 按尝试策略筛选 Android 解码候选列表。
///
/// - 当 `require_hardware == true` 时，严格只返回带非空名且非已知软件实现（`c2.android.*` /
///   `OMX.google.*` / `c2.google.*`）的硬件候选，绝不静默落入 CPU 软件解码器；
/// - 当 `require_hardware == false` 时，保持既有按 `prefer_hardware` 排序的行为。
pub fn select_decoder_candidates_for_attempt(
    codec_kind: Codec,
    all: &[CodecCandidate],
    prefer_hardware: bool,
    require_hardware: bool,
) -> Vec<CodecCandidate> {
    let mut matched: Vec<CodecCandidate> = all
        .iter()
        .filter(|c| !c.encoder && Codec::parse_lossy(&c.codec) == Some(codec_kind))
        .filter(|c| !require_hardware || is_named_hardware(c))
        .cloned()
        .collect();
    if require_hardware || prefer_hardware {
        matched.sort_by_key(|c| {
            std::cmp::Reverse((
                is_named_hardware(c),
                c.low_latency,
                u64::from(c.max_width) * u64::from(c.max_height),
            ))
        });
        return matched;
    }
    let mut sw_only: Vec<CodecCandidate> = matched
        .iter()
        .filter(|c| !is_named_hardware(c))
        .cloned()
        .collect();
    if !sw_only.is_empty() {
        sw_only.sort_by_key(|c| {
            std::cmp::Reverse((
                c.low_latency,
                u64::from(c.max_width) * u64::from(c.max_height),
            ))
        });
        return sw_only;
    }
    matched
}

pub(crate) fn supports_hardware_hevc_encoder_for(candidates: &[CodecCandidate]) -> bool {
    candidates.iter().any(|c| {
        c.encoder
            && is_named_hardware(c)
            && Codec::parse_lossy(&c.codec) == Some(Codec::Hevc)
            && c.max_width >= MIN_HOST_HW_ENCODER_WIDTH
            && c.max_height >= MIN_HOST_HW_ENCODER_HEIGHT
    })
}

pub fn supports_hardware_hevc_decoder_for(candidates: &[CodecCandidate]) -> bool {
    candidates.iter().any(|c| {
        !c.encoder && is_named_hardware(c) && Codec::parse_lossy(&c.codec) == Some(Codec::Hevc)
    })
}

pub(crate) fn probed_encode_capabilities_for(
    candidates: &[CodecCandidate],
) -> Vec<CodecCapability> {
    let mut caps = Vec::new();

    if let Some(hevc) = candidates
        .iter()
        .filter(|c| {
            c.encoder
                && is_named_hardware(c)
                && Codec::parse_lossy(&c.codec) == Some(Codec::Hevc)
                && c.max_width >= MIN_HOST_HW_ENCODER_WIDTH
                && c.max_height >= MIN_HOST_HW_ENCODER_HEIGHT
        })
        .max_by_key(|c| {
            (
                c.low_latency,
                u64::from(c.max_width) * u64::from(c.max_height),
            )
        })
    {
        caps.push(CodecCapability {
            codec: Codec::Hevc,
            hardware: true,
            max_width: hevc.max_width.max(1920),
            max_height: hevc.max_height.max(1080),
            max_pixel_rate: 600_000_000,
            screen_content_tools: false,
            chroma: ChromaSubsampling::Yuv420,
            latency_tier: LatencyTier::UltraLow,
        });
    }

    if let Some(h264) = candidates
        .iter()
        .filter(|c| c.encoder && Codec::parse_lossy(&c.codec) == Some(Codec::H264))
        .max_by_key(|c| {
            (
                is_named_hardware(c),
                c.low_latency,
                u64::from(c.max_width) * u64::from(c.max_height),
            )
        })
    {
        let is_hw = is_named_hardware(h264);
        caps.push(CodecCapability {
            codec: Codec::H264,
            hardware: is_hw,
            max_width: h264.max_width.max(1920),
            max_height: h264.max_height.max(1080),
            max_pixel_rate: 280_000_000,
            screen_content_tools: false,
            chroma: ChromaSubsampling::Yuv420,
            latency_tier: if is_hw {
                LatencyTier::UltraLow
            } else {
                LatencyTier::Normal
            },
        });
    } else {
        // 未上报任何 H.264 编码候选（如旧版 APK 仅上报解码候选或空列表）时，
        // 仅保留通用 MIME 兼容条目且诚实标注 hardware=false，绝不虚构硬件编码能力。
        caps.push(CodecCapability {
            codec: Codec::H264,
            hardware: false,
            max_width: 3840,
            max_height: 2160,
            max_pixel_rate: 280_000_000,
            screen_content_tools: false,
            chroma: ChromaSubsampling::Yuv420,
            latency_tier: LatencyTier::Normal,
        });
    }

    caps
}

pub(crate) fn probed_decode_capabilities_for(
    candidates: &[CodecCandidate],
    prefer_hw: bool,
) -> Vec<CodecCapability> {
    let mut caps = Vec::new();

    for target_codec in [Codec::Av1, Codec::Hevc, Codec::H264] {
        let best = candidates
            .iter()
            .filter(|c| !c.encoder && Codec::parse_lossy(&c.codec) == Some(target_codec))
            .filter(|c| prefer_hw || !is_named_hardware(c))
            .max_by_key(|c| {
                (
                    is_named_hardware(c),
                    c.low_latency,
                    u64::from(c.max_width) * u64::from(c.max_height),
                )
            });

        let Some(cand) = best else {
            continue;
        };

        let cand_hw = is_named_hardware(cand);
        if target_codec != Codec::H264 && (!prefer_hw || !cand_hw) {
            continue;
        }

        let max_w = cand.max_width.max(1920);
        let max_h = cand.max_height.max(1080);
        let default_rate = match target_codec {
            Codec::H264 => 280_000_000,
            Codec::Hevc => 600_000_000,
            Codec::Av1 => 500_000_000,
        };
        let effective_hw = prefer_hw && cand_hw;
        let latency_tier = if !effective_hw {
            LatencyTier::Normal
        } else if cand.low_latency && target_codec != Codec::Av1 {
            LatencyTier::UltraLow
        } else if cand.low_latency || target_codec == Codec::Av1 {
            LatencyTier::Low
        } else {
            LatencyTier::UltraLow
        };

        caps.push(CodecCapability {
            codec: target_codec,
            hardware: effective_hw,
            max_width: max_w,
            max_height: max_h,
            max_pixel_rate: default_rate,
            screen_content_tools: false,
            chroma: ChromaSubsampling::Yuv420,
            latency_tier,
        });
    }

    if !caps.iter().any(|c| c.codec == Codec::H264) {
        let has_hw_h264 = prefer_hw
            && candidates.iter().any(|c| {
                !c.encoder
                    && is_named_hardware(c)
                    && Codec::parse_lossy(&c.codec) == Some(Codec::H264)
            });
        caps.push(CodecCapability {
            codec: Codec::H264,
            hardware: has_hw_h264,
            max_width: 3840,
            max_height: 2160,
            max_pixel_rate: 280_000_000,
            screen_content_tools: false,
            chroma: ChromaSubsampling::Yuv420,
            latency_tier: if has_hw_h264 {
                LatencyTier::UltraLow
            } else {
                LatencyTier::Normal
            },
        });
    }

    caps
}

/// 生成 Android 平台双方向（编码 + 解码）真实编解码能力依据快照。
pub fn probed_codec_evidence_snapshot(
    candidates: &[CodecCandidate],
    prefer_hw_decode: bool,
    revision: u64,
) -> CodecEvidenceSnapshot {
    let mut encode = Vec::with_capacity(3);
    let mut decode = Vec::with_capacity(3);

    // 1. 编码方向（Android Host）
    encode.push(CodecEvidence::unsupported(
        CodecDirection::Encode,
        Codec::Av1,
        CodecRestrictionReason::NoImplementation,
        revision,
    ));

    if supports_hardware_hevc_encoder_for(candidates) {
        encode.push(CodecEvidence::supported(
            CodecDirection::Encode,
            Codec::Hevc,
            CodecAccelerationEvidence::DeclaredHardware,
            revision,
        ));
    } else {
        encode.push(CodecEvidence::unsupported(
            CodecDirection::Encode,
            Codec::Hevc,
            CodecRestrictionReason::NoImplementation,
            revision,
        ));
    }

    let h264_enc_hw = candidates.iter().any(|c| {
        c.encoder && is_named_hardware(c) && Codec::parse_lossy(&c.codec) == Some(Codec::H264)
    });
    let h264_enc_sw = candidates.iter().any(|c| {
        c.encoder && !is_named_hardware(c) && Codec::parse_lossy(&c.codec) == Some(Codec::H264)
    });
    if h264_enc_hw {
        encode.push(CodecEvidence::supported(
            CodecDirection::Encode,
            Codec::H264,
            CodecAccelerationEvidence::DeclaredHardware,
            revision,
        ));
    } else if h264_enc_sw {
        encode.push(CodecEvidence::supported(
            CodecDirection::Encode,
            Codec::H264,
            CodecAccelerationEvidence::Software,
            revision,
        ));
    } else {
        encode.push(
            CodecEvidence::supported(
                CodecDirection::Encode,
                Codec::H264,
                CodecAccelerationEvidence::Unverified,
                revision,
            )
            .with_reason(CodecRestrictionReason::UnknownCapability),
        );
    }

    // 2. 解码方向（Android Controller）
    let has_any_decoder_probe = candidates.iter().any(|c| !c.encoder);
    for codec in CodecEvidenceSnapshot::ALL_CODECS {
        let has_hw = candidates.iter().any(|c| {
            !c.encoder && is_named_hardware(c) && Codec::parse_lossy(&c.codec) == Some(codec)
        });
        let has_sw = candidates.iter().any(|c| {
            !c.encoder && !is_named_hardware(c) && Codec::parse_lossy(&c.codec) == Some(codec)
        });

        let ev = if !prefer_hw_decode {
            if has_sw {
                CodecEvidence::supported(
                    CodecDirection::Decode,
                    codec,
                    CodecAccelerationEvidence::Software,
                    revision,
                )
            } else if has_hw {
                if codec == Codec::H264 {
                    // 设备仅存在硬件 H.264 解码器时，select_decoder_candidates_for_attempt 会兜底使用该硬件候选以保活画面，
                    // 因此诚实保留 Supported(DeclaredHardware) 并附 HardwareDisabled 提示，不把会话留成 0 可用格式。
                    CodecEvidence::supported(
                        CodecDirection::Decode,
                        Codec::H264,
                        CodecAccelerationEvidence::DeclaredHardware,
                        revision,
                    )
                    .with_reason(CodecRestrictionReason::HardwareDisabled)
                } else {
                    CodecEvidence::unsupported(
                        CodecDirection::Decode,
                        codec,
                        CodecRestrictionReason::HardwareDisabled,
                        revision,
                    )
                }
            } else if codec == Codec::H264 && !has_any_decoder_probe {
                CodecEvidence::supported(
                    CodecDirection::Decode,
                    Codec::H264,
                    CodecAccelerationEvidence::Software,
                    revision,
                )
                .with_reason(CodecRestrictionReason::UnknownCapability)
            } else {
                CodecEvidence::unsupported(
                    CodecDirection::Decode,
                    codec,
                    CodecRestrictionReason::NoImplementation,
                    revision,
                )
            }
        } else if has_hw {
            CodecEvidence::supported(
                CodecDirection::Decode,
                codec,
                CodecAccelerationEvidence::DeclaredHardware,
                revision,
            )
        } else if has_sw {
            CodecEvidence::supported(
                CodecDirection::Decode,
                codec,
                CodecAccelerationEvidence::Software,
                revision,
            )
        } else if !has_any_decoder_probe {
            if codec == Codec::H264 {
                CodecEvidence::supported(
                    CodecDirection::Decode,
                    Codec::H264,
                    CodecAccelerationEvidence::Unverified,
                    revision,
                )
                .with_reason(CodecRestrictionReason::UnknownCapability)
            } else {
                CodecEvidence {
                    direction: CodecDirection::Decode,
                    codec,
                    support: CodecSupportState::Unknown,
                    has_candidate: false,
                    acceleration: CodecAccelerationEvidence::Unverified,
                    max_width: None,
                    max_height: None,
                    reason: CodecRestrictionReason::UnknownCapability,
                    revision,
                }
            }
        } else {
            CodecEvidence::unsupported(
                CodecDirection::Decode,
                codec,
                CodecRestrictionReason::NoImplementation,
                revision,
            )
        };
        decode.push(ev);
    }

    CodecEvidenceSnapshot {
        encode,
        decode,
        revision,
    }
}
