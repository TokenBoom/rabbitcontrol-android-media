use super::*;

fn sample_candidates() -> Vec<CodecCandidate> {
    vec![
        CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.android.hevc.decoder".to_string(),
            hardware: false,
            low_latency: false,
            max_width: 4096,
            max_height: 4096,
            encoder: false,
        },
        CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.qti.hevc.decoder".to_string(),
            hardware: true,
            low_latency: false,
            max_width: 4096,
            max_height: 2176,
            encoder: false,
        },
        CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.qti.hevc.decoder.low_latency".to_string(),
            hardware: true,
            low_latency: true,
            max_width: 4096,
            max_height: 2176,
            encoder: false,
        },
        CodecCandidate {
            codec: "h264".to_string(),
            name: "c2.qti.avc.decoder.low_latency".to_string(),
            hardware: true,
            low_latency: true,
            max_width: 4096,
            max_height: 2176,
            encoder: false,
        },
    ]
}

#[test]
fn select_decoder_candidates_prefers_hw_with_sw_fallback() {
    let selected = select_decoder_candidates(Codec::Hevc, &sample_candidates(), true);
    let names: Vec<&str> = selected.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "c2.qti.hevc.decoder.low_latency",
            "c2.qti.hevc.decoder",
            "c2.android.hevc.decoder",
        ]
    );
}

#[test]
fn select_decoder_candidates_forces_sw_only_when_preferred() {
    let selected = select_decoder_candidates(Codec::Hevc, &sample_candidates(), false);
    let names: Vec<&str> = selected.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, vec!["c2.android.hevc.decoder"]);

    // If a codec only has hardware decoders on this device, falls back rather than returning empty.
    let h264_fallback = select_decoder_candidates(Codec::H264, &sample_candidates(), false);
    assert_eq!(h264_fallback.len(), 1);
    assert_eq!(h264_fallback[0].name, "c2.qti.avc.decoder.low_latency");
}

#[test]
fn set_prefer_hardware_decode_updates_flag_and_generation() {
    let _guard = media_test_lock();
    set_prefer_hardware_decode(true);
    let g1 = DECODE_PREF_GEN.load(Ordering::Acquire);
    set_prefer_hardware_decode(false);
    assert!(!prefer_hardware_decode());
    assert!(DECODE_PREF_GEN.load(Ordering::Acquire) > g1);
    set_prefer_hardware_decode(true);
    assert!(prefer_hardware_decode());
}

#[test]
fn probed_decode_capabilities_respects_software_only_mode() {
    let _guard = media_test_lock();
    let prev_cands = get_codec_candidates();
    let prev_pref = prefer_hardware_decode();

    set_codec_candidates(vec![
        CodecCandidate {
            codec: "av1".to_string(),
            name: "c2.qti.av1.decoder.low_latency".to_string(),
            hardware: true,
            low_latency: true,
            max_width: 4096,
            max_height: 2176,
            encoder: false,
        },
        CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.qti.hevc.decoder.low_latency".to_string(),
            hardware: true,
            low_latency: true,
            max_width: 4096,
            max_height: 2176,
            encoder: false,
        },
        CodecCandidate {
            codec: "h264".to_string(),
            name: "c2.qti.avc.decoder.low_latency".to_string(),
            hardware: true,
            low_latency: true,
            max_width: 4096,
            max_height: 2176,
            encoder: false,
        },
        CodecCandidate {
            codec: "h264".to_string(),
            name: "c2.android.avc.decoder".to_string(),
            hardware: false,
            low_latency: false,
            max_width: 1920,
            max_height: 1080,
            encoder: false,
        },
    ]);

    set_prefer_hardware_decode(false);
    let sw_caps = probed_decode_capabilities();
    assert_eq!(sw_caps.len(), 1);
    assert_eq!(sw_caps[0].codec, Codec::H264);
    assert!(!sw_caps[0].hardware);
    assert_eq!(sw_caps[0].latency_tier, LatencyTier::Normal);

    // Even when only hardware candidates exist, software-only mode must not advertise hardware=true.
    set_codec_candidates(vec![CodecCandidate {
        codec: "h264".to_string(),
        name: "c2.qti.avc.decoder.low_latency".to_string(),
        hardware: true,
        low_latency: true,
        max_width: 4096,
        max_height: 2176,
        encoder: false,
    }]);
    let sw_fallback_caps = probed_decode_capabilities();
    assert_eq!(sw_fallback_caps.len(), 1);
    assert_eq!(sw_fallback_caps[0].codec, Codec::H264);
    assert!(!sw_fallback_caps[0].hardware);
    assert_eq!(sw_fallback_caps[0].latency_tier, LatencyTier::Normal);

    // Pure variant check without global state.
    let hw_caps = probed_decode_capabilities_for(&sample_candidates(), true);
    assert!(hw_caps.iter().any(|c| c.codec == Codec::Hevc && c.hardware));

    set_prefer_hardware_decode(prev_pref);
    set_codec_candidates(prev_cands);
}

#[test]
fn decoder_selection_and_caps_ignore_encoder_candidates_and_default_legacy_json() {
    let json = r#"[
        {"codec":"hevc","name":"c2.qti.hevc.encoder","hardware":true,"low_latency":true,"max_width":8192,"max_height":4320,"encoder":true},
        {"codec":"av1","name":"c2.qti.av1.encoder","hardware":true,"low_latency":true,"max_width":4096,"max_height":2160,"encoder":true},
        {"codec":"hevc","name":"c2.qti.hevc.decoder","hardware":true,"low_latency":false,"max_width":4096,"max_height":2176,"encoder":false},
        {"codec":"h264","name":"c2.qti.avc.decoder.legacy","hardware":true,"low_latency":true,"max_width":3840,"max_height":2160}
    ]"#;
    let parsed: Vec<CodecCandidate> = serde_json::from_str(json).expect("parse mixed candidates");
    let hevc_decoders = select_decoder_candidates(Codec::Hevc, &parsed, true);
    assert_eq!(hevc_decoders.len(), 1);
    assert_eq!(hevc_decoders[0].name, "c2.qti.hevc.decoder");

    let av1_decoders = select_decoder_candidates(Codec::Av1, &parsed, true);
    assert!(
        av1_decoders.is_empty(),
        "encoder-only AV1 entry must never enter decoder selection"
    );

    let h264_decoders = select_decoder_candidates(Codec::H264, &parsed, true);
    assert_eq!(h264_decoders.len(), 1);
    assert_eq!(h264_decoders[0].name, "c2.qti.avc.decoder.legacy");

    let caps = probed_decode_capabilities_for(&parsed, true);
    assert!(
        !caps.iter().any(|c| c.codec == Codec::Av1),
        "encoder-only AV1 entry must not be advertised as hardware decode capability"
    );
    let hevc_cap = caps
        .iter()
        .find(|c| c.codec == Codec::Hevc)
        .expect("HEVC decoder cap");
    assert_eq!((hevc_cap.max_width, hevc_cap.max_height), (4096, 2176));
}

#[test]
fn drainer_active_poll_budget_uses_cold_start_window_until_first_frame_renders() {
    let cold = stream::drainer_active_poll_budget(false);
    let steady = stream::drainer_active_poll_budget(true);
    assert_eq!(cold, stream::DRAINER_COLD_START_POLLS);
    assert_eq!(steady, stream::DRAINER_STEADY_POLLS);
    assert!(cold > steady);
}

fn test_av1_seq_tu(width: u32, height: u32) -> Vec<u8> {
    let mut bits = Vec::new();
    let push_bit = |b: u8, len: &mut usize, buf: &mut Vec<u8>| {
        if (*len).is_multiple_of(8) {
            buf.push(0);
        }
        if b != 0 {
            let i = *len / 8;
            buf[i] |= 1 << (7 - (*len % 8));
        }
        *len += 1;
    };
    let mut bit_len = 0usize;
    let push_bits = |val: u32, n: u8, len: &mut usize, buf: &mut Vec<u8>| {
        for i in (0..n).rev() {
            push_bit(((val >> i) & 1) as u8, len, buf);
        }
    };
    push_bits(0, 3, &mut bit_len, &mut bits); // seq_profile = 0
    push_bits(0, 1, &mut bit_len, &mut bits); // still_picture = 0
    push_bits(1, 1, &mut bit_len, &mut bits); // reduced_still_picture_header = 1
    push_bits(8, 5, &mut bit_len, &mut bits); // seq_level_idx_0
    push_bits(11, 4, &mut bit_len, &mut bits); // frame_width_bits_minus_1 = 11
    push_bits(11, 4, &mut bit_len, &mut bits); // frame_height_bits_minus_1 = 11
    push_bits(width - 1, 12, &mut bit_len, &mut bits);
    push_bits(height - 1, 12, &mut bit_len, &mut bits);

    let mut tu = vec![(1u8 << 3) | 0x02, bits.len() as u8];
    tu.extend_from_slice(&bits);
    tu.extend_from_slice(&[(6u8 << 3) | 0x02, 2, 0xAA, 0xBB]);
    tu
}

#[test]
fn decoder_stream_state_tracks_av1_sequence_header_and_output_format_changes() {
    let mut state = super::stream::DecoderStreamState::new(1280, 720, Codec::Av1);
    let tu1 = test_av1_seq_tu(1920, 1080);
    let m1 = state.inspect_packet(&tu1, FrameKind::Idr);
    assert!(m1.has_payload);
    assert!(m1.csd_changed);
    assert_eq!((state.width, state.height), (1920, 1080));

    // Same sequence header should not trigger rebuild
    let m1_repeat = state.inspect_packet(&tu1, FrameKind::Idr);
    assert!(!m1_repeat.csd_changed);

    // New resolution in OBU_SEQUENCE_HEADER triggers csd_changed and updates dimensions
    let tu2 = test_av1_seq_tu(2560, 1440);
    let m2 = state.inspect_packet(&tu2, FrameKind::Idr);
    assert!(m2.csd_changed);
    assert_eq!((state.width, state.height), (2560, 1440));

    // OUTPUT_FORMAT_CHANGED packed dimensions also update dimensions
    assert!(state.apply_output_format_packed(super::stream::pack_dimensions(2560, 1600)));
    assert_eq!((state.width, state.height), (2560, 1600));
}

#[test]
fn probed_encode_capabilities_gates_hw_hevc_and_never_advertises_av1() {
    // 1. Legacy decoder-only APK: zero `encoder: true` candidates -> H.264-only fallback.
    let legacy = vec![CodecCandidate {
        codec: "hevc".to_string(),
        name: "c2.qti.hevc.decoder.low_latency".to_string(),
        hardware: true,
        low_latency: true,
        max_width: 4096,
        max_height: 2176,
        encoder: false,
    }];
    assert!(!supports_hardware_hevc_encoder_for(&legacy));
    let legacy_caps = probed_encode_capabilities_for(&legacy);
    assert_eq!(legacy_caps.len(), 1);
    assert_eq!(legacy_caps[0].codec, Codec::H264);
    assert!(legacy_caps[0].hardware);
    assert_eq!(legacy_caps[0].latency_tier, LatencyTier::UltraLow);

    // 2. Software-only HEVC encoder or tiny resolution HEVC encoder must never enable HEVC.
    let sw_hevc = vec![
        CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.android.hevc.encoder".to_string(),
            hardware: false,
            low_latency: false,
            max_width: 3840,
            max_height: 2160,
            encoder: true,
        },
        CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.broken.tiny.hevc.encoder".to_string(),
            hardware: true,
            low_latency: true,
            max_width: 320,
            max_height: 240,
            encoder: true,
        },
    ];
    assert!(!supports_hardware_hevc_encoder_for(&sw_hevc));
    let sw_caps = probed_encode_capabilities_for(&sw_hevc);
    assert_eq!(sw_caps.len(), 1);
    assert_eq!(sw_caps[0].codec, Codec::H264);

    // 3. Hardware HEVC encoder (even without FEATURE_LowLatency) + HW AV1 encoder:
    //    must expose HEVC as UltraLow + H.264, and must NEVER advertise AV1.
    let full = vec![
        CodecCandidate {
            codec: "av1".to_string(),
            name: "c2.qti.av1.encoder".to_string(),
            hardware: true,
            low_latency: true,
            max_width: 4096,
            max_height: 2160,
            encoder: true,
        },
        CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.qti.hevc.encoder".to_string(),
            hardware: true,
            low_latency: false,
            max_width: 4096,
            max_height: 2176,
            encoder: true,
        },
        CodecCandidate {
            codec: "h264".to_string(),
            name: "c2.qti.avc.encoder".to_string(),
            hardware: true,
            low_latency: false,
            max_width: 3840,
            max_height: 2160,
            encoder: true,
        },
    ];
    assert!(supports_hardware_hevc_encoder_for(&full));
    let full_caps = probed_encode_capabilities_for(&full);
    assert_eq!(full_caps.len(), 2);
    assert_eq!(full_caps[0].codec, Codec::Hevc);
    assert!(full_caps[0].hardware);
    assert_eq!(full_caps[0].latency_tier, LatencyTier::UltraLow);
    assert_eq!(
        (full_caps[0].max_width, full_caps[0].max_height),
        (4096, 2176)
    );
    assert_eq!(full_caps[1].codec, Codec::H264);
    assert_eq!(full_caps[1].latency_tier, LatencyTier::UltraLow);
    assert!(!full_caps.iter().any(|c| c.codec == Codec::Av1));
}
