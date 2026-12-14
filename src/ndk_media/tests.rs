use super::*;
use rc_pipeline::{
    CodecAccelerationEvidence, CodecRestrictionReason, CodecSupportState, LatencyTier,
};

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
            supports_vbr: true,
            supports_cbr: true,
        },
        CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.qti.hevc.decoder".to_string(),
            hardware: true,
            low_latency: false,
            max_width: 4096,
            max_height: 2176,
            encoder: false,
            supports_vbr: true,
            supports_cbr: true,
        },
        CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.qti.hevc.decoder.low_latency".to_string(),
            hardware: true,
            low_latency: true,
            max_width: 4096,
            max_height: 2176,
            encoder: false,
            supports_vbr: true,
            supports_cbr: true,
        },
        CodecCandidate {
            codec: "h264".to_string(),
            name: "c2.qti.avc.decoder.low_latency".to_string(),
            hardware: true,
            low_latency: true,
            max_width: 4096,
            max_height: 2176,
            encoder: false,
            supports_vbr: true,
            supports_cbr: true,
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
            supports_vbr: true,
            supports_cbr: true,
        },
        CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.qti.hevc.decoder.low_latency".to_string(),
            hardware: true,
            low_latency: true,
            max_width: 4096,
            max_height: 2176,
            encoder: false,
            supports_vbr: true,
            supports_cbr: true,
        },
        CodecCandidate {
            codec: "h264".to_string(),
            name: "c2.qti.avc.decoder.low_latency".to_string(),
            hardware: true,
            low_latency: true,
            max_width: 4096,
            max_height: 2176,
            encoder: false,
            supports_vbr: true,
            supports_cbr: true,
        },
        CodecCandidate {
            codec: "h264".to_string(),
            name: "c2.android.avc.decoder".to_string(),
            hardware: false,
            low_latency: false,
            max_width: 1920,
            max_height: 1080,
            encoder: false,
            supports_vbr: true,
            supports_cbr: true,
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
        supports_vbr: true,
        supports_cbr: true,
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
        supports_vbr: true,
        supports_cbr: true,
    }];
    assert!(!supports_hardware_hevc_encoder_for(&legacy));
    let legacy_caps = probed_encode_capabilities_for(&legacy);
    assert_eq!(legacy_caps.len(), 1);
    assert_eq!(legacy_caps[0].codec, Codec::H264);
    assert!(!legacy_caps[0].hardware);
    assert_eq!(legacy_caps[0].latency_tier, LatencyTier::Normal);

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
            supports_vbr: true,
            supports_cbr: true,
        },
        CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.broken.tiny.hevc.encoder".to_string(),
            hardware: true,
            low_latency: true,
            max_width: 320,
            max_height: 240,
            encoder: true,
            supports_vbr: true,
            supports_cbr: true,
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
            supports_vbr: true,
            supports_cbr: true,
        },
        CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.qti.hevc.encoder".to_string(),
            hardware: true,
            low_latency: false,
            max_width: 4096,
            max_height: 2176,
            encoder: true,
            supports_vbr: true,
            supports_cbr: true,
        },
        CodecCandidate {
            codec: "h264".to_string(),
            name: "c2.qti.avc.encoder".to_string(),
            hardware: true,
            low_latency: false,
            max_width: 3840,
            max_height: 2160,
            encoder: true,
            supports_vbr: true,
            supports_cbr: true,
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

#[test]
fn input_dequeue_policy_rides_out_transient_try_again_and_wakes_drainer() {
    use super::input_policy::{
        dequeue_input_with_policy, InputDequeueOutcome, AMEDIACODEC_INFO_TRY_AGAIN_LATER,
        IDR_DEQUEUE_SLICES_US, IDR_POST_FLUSH_SLICES_US, P_FRAME_DEQUEUE_SLICES_US,
    };

    // P-frame budget stays strictly below 16.67 ms (1 frame @ 60 fps); IDR budget <= 20 ms + 6 ms post-flush.
    let p_total_us: i64 = P_FRAME_DEQUEUE_SLICES_US.iter().sum();
    let idr_total_us: i64 = IDR_DEQUEUE_SLICES_US.iter().sum();
    let post_flush_total_us: i64 = IDR_POST_FLUSH_SLICES_US.iter().sum();
    assert_eq!(p_total_us, 12_000);
    assert!(p_total_us < 16_667);
    assert_eq!(idr_total_us, 20_000);
    assert_eq!(post_flush_total_us, 6_000);

    // Succeed on 3rd attempt after two TRY_AGAIN_LATER misses (simulating ~8.5 ms HEVC burst).
    let mut responses = [
        AMEDIACODEC_INFO_TRY_AGAIN_LATER,
        AMEDIACODEC_INFO_TRY_AGAIN_LATER,
        7,
    ]
    .into_iter();
    let mut seen_timeouts = Vec::new();
    let mut wakes = 0u32;
    let outcome = dequeue_input_with_policy(
        P_FRAME_DEQUEUE_SLICES_US,
        |timeout_us| {
            seen_timeouts.push(timeout_us);
            responses.next().unwrap_or(AMEDIACODEC_INFO_TRY_AGAIN_LATER)
        },
        || wakes += 1,
    );
    assert_eq!(
        outcome,
        InputDequeueOutcome::Acquired {
            index: 7,
            retries: 2
        }
    );
    assert_eq!(seen_timeouts, vec![1_500, 3_500, 3_500]);
    assert_eq!(wakes, 2);
}

#[test]
fn input_dequeue_policy_aborts_immediately_on_negative_codec_error() {
    use super::input_policy::{
        dequeue_input_with_policy, InputDequeueOutcome, AMEDIACODEC_INFO_TRY_AGAIN_LATER,
        IDR_DEQUEUE_SLICES_US,
    };

    let mut responses = [AMEDIACODEC_INFO_TRY_AGAIN_LATER, -10_000, 0].into_iter();
    let mut calls = 0u32;
    let mut wakes = 0u32;
    let outcome = dequeue_input_with_policy(
        IDR_DEQUEUE_SLICES_US,
        |_| {
            calls += 1;
            responses.next().unwrap_or(-1)
        },
        || wakes += 1,
    );
    assert_eq!(
        outcome,
        InputDequeueOutcome::CodecError {
            code: -10_000,
            retries: 1
        }
    );
    assert_eq!(
        calls, 2,
        "must abort immediately without wasting later slices"
    );
    assert_eq!(wakes, 1);
}

#[test]
fn input_dequeue_policy_times_out_cleanly_after_all_slices() {
    use super::input_policy::{
        dequeue_input_with_policy, InputDequeueOutcome, AMEDIACODEC_INFO_TRY_AGAIN_LATER,
        P_FRAME_DEQUEUE_SLICES_US,
    };

    let mut wakes = 0u32;
    let outcome = dequeue_input_with_policy(
        P_FRAME_DEQUEUE_SLICES_US,
        |_| AMEDIACODEC_INFO_TRY_AGAIN_LATER,
        || wakes += 1,
    );
    assert_eq!(
        outcome,
        InputDequeueOutcome::TimedOut {
            retries: P_FRAME_DEQUEUE_SLICES_US.len() as u32
        }
    );
    assert_eq!(wakes, (P_FRAME_DEQUEUE_SLICES_US.len() - 1) as u32);
}

#[test]
fn compute_next_max_input_size_rounds_up_caps_at_4mib_and_stops_growth() {
    use super::input_policy::{
        compute_next_max_input_size, INPUT_SIZE_HINT_STEP_BYTES, MAX_INPUT_SIZE_HINT_CAP_BYTES,
    };

    assert_eq!(compute_next_max_input_size(0, 0), None);
    assert_eq!(
        compute_next_max_input_size(0, MAX_INPUT_SIZE_HINT_CAP_BYTES + 1),
        None
    );
    assert_eq!(
        compute_next_max_input_size(0, 1),
        Some(INPUT_SIZE_HINT_STEP_BYTES)
    );
    assert_eq!(
        compute_next_max_input_size(0, 600_000),
        Some(3 * INPUT_SIZE_HINT_STEP_BYTES)
    );
    // Same or smaller size than active hint returns None so OEMs that ignore max-input-size never loop.
    assert_eq!(
        compute_next_max_input_size(3 * INPUT_SIZE_HINT_STEP_BYTES, 600_000),
        None
    );
    assert_eq!(
        compute_next_max_input_size(
            3 * INPUT_SIZE_HINT_STEP_BYTES,
            MAX_INPUT_SIZE_HINT_CAP_BYTES
        ),
        Some(MAX_INPUT_SIZE_HINT_CAP_BYTES)
    );
    assert_eq!(
        compute_next_max_input_size(MAX_INPUT_SIZE_HINT_CAP_BYTES, MAX_INPUT_SIZE_HINT_CAP_BYTES),
        None
    );
}

#[test]
fn build_configure_try_modes_preserves_legacy_order_and_prioritizes_max_input_size_when_bumped() {
    use super::input_policy::build_configure_try_modes;

    assert_eq!(
        build_configure_try_modes(true, 0),
        vec![
            (true, true, false),
            (true, false, false),
            (false, false, false)
        ]
    );
    assert_eq!(
        build_configure_try_modes(false, 0),
        vec![(false, false, false)]
    );
    assert_eq!(
        build_configure_try_modes(true, 524_288),
        vec![
            (true, true, true),
            (true, false, true),
            (false, false, true),
            (true, true, false),
            (true, false, false),
            (false, false, false),
        ]
    );
    assert_eq!(
        build_configure_try_modes(false, 524_288),
        vec![(false, false, true), (false, false, false)]
    );
}

#[test]
fn throttled_diag_event_handles_zero_ms_cooldown_reset_and_disabled_fast_path() {
    use super::input_policy::{try_emit_diag_event_with, DIAG_LOG_COOLDOWN_MS, THROTTLE_UNSET};

    let slot = AtomicU64::new(THROTTLE_UNSET);
    let mut emitted = Vec::new();
    let mut formatted_calls = 0u32;

    // Disabled fast-path must never invoke `msg_fn` or mutate slot.
    assert!(!try_emit_diag_event_with(
        false,
        &slot,
        0,
        || {
            formatted_calls += 1;
            "should-not-format".to_string()
        },
        |m| emitted.push(m.to_string()),
    ));
    assert_eq!(formatted_calls, 0);
    assert_eq!(slot.load(Ordering::Acquire), THROTTLE_UNSET);

    // First event at `now_ms = 0` emits cleanly (no sentinel collision with THROTTLE_UNSET).
    assert!(try_emit_diag_event_with(
        true,
        &slot,
        0,
        || {
            formatted_calls += 1;
            "first@0".to_string()
        },
        |m| emitted.push(m.to_string()),
    ));
    assert_eq!(emitted, vec!["first@0"]);
    assert_eq!(slot.load(Ordering::Acquire), 0);

    // Duplicate at 0 ms and within cooldown window (< 500 ms) must be suppressed without formatting.
    assert!(!try_emit_diag_event_with(
        true,
        &slot,
        0,
        || {
            formatted_calls += 1;
            "dup@0".to_string()
        },
        |m| emitted.push(m.to_string()),
    ));
    assert!(!try_emit_diag_event_with(
        true,
        &slot,
        DIAG_LOG_COOLDOWN_MS - 1,
        || {
            formatted_calls += 1;
            "dup@499".to_string()
        },
        |m| emitted.push(m.to_string()),
    ));
    assert_eq!(formatted_calls, 1);

    // At exactly cooldown boundary (`500 ms`), event emits.
    assert!(try_emit_diag_event_with(
        true,
        &slot,
        DIAG_LOG_COOLDOWN_MS,
        || {
            formatted_calls += 1;
            "second@500".to_string()
        },
        |m| emitted.push(m.to_string()),
    ));
    assert_eq!(emitted, vec!["first@0", "second@500"]);

    // Resetting slot to THROTTLE_UNSET immediately allows next event even at earlier timestamp.
    slot.store(THROTTLE_UNSET, Ordering::Release);
    assert!(try_emit_diag_event_with(
        true,
        &slot,
        10,
        || "after-reset@10".to_string(),
        |m| emitted.push(m.to_string()),
    ));
    assert_eq!(emitted, vec!["first@0", "second@500", "after-reset@10"]);

    // Clamping u64::MAX never writes back THROTTLE_UNSET.
    assert!(try_emit_diag_event_with(
        true,
        &slot,
        u64::MAX,
        || "at-max".to_string(),
        |m| emitted.push(m.to_string()),
    ));
    assert_eq!(slot.load(Ordering::Acquire), THROTTLE_UNSET - 1);
    assert!(!try_emit_diag_event_with(
        true,
        &slot,
        u64::MAX,
        || "dup-at-max".to_string(),
        |m| emitted.push(m.to_string()),
    ));
}

#[test]
fn media_diagnostics_tracks_and_resets_input_dequeue_counters_and_max_us() {
    use super::input_policy::{
        observe_decode_us, observe_input_dequeue_us, record_input_buffer_too_small,
        record_input_dequeue_error, record_input_dequeue_retries, record_input_dequeue_timeout,
        record_need_keyframe_return, DecodeDurationGuard,
    };

    let _guard = media_test_lock();
    struct ResetDiagGuard;
    impl Drop for ResetDiagGuard {
        fn drop(&mut self) {
            reset_media_diagnostics();
        }
    }
    let _reset = ResetDiagGuard;

    reset_media_diagnostics();
    record_input_dequeue_retries(3);
    record_input_dequeue_retries(0);
    record_input_dequeue_timeout();
    record_input_dequeue_error();
    record_input_dequeue_error();
    record_input_buffer_too_small();
    record_need_keyframe_return();
    observe_input_dequeue_us(4_200);
    observe_input_dequeue_us(1_100);
    observe_decode_us(9_500);
    observe_decode_us(3_000);
    {
        let _timer = DecodeDurationGuard::start();
    }

    let snap = media_diagnostics();
    assert_eq!(snap.input_dequeue_retries, 3);
    assert_eq!(snap.input_dequeue_timeouts, 1);
    assert_eq!(snap.input_dequeue_errors, 2);
    assert_eq!(snap.input_buffer_too_small, 1);
    assert_eq!(snap.need_keyframe_returns, 1);
    assert_eq!(snap.input_dequeue_max_us, 4_200);
    assert!(snap.decode_max_us >= 9_500);

    // Verify camelCase JSON contract preserves all 8 legacy fields and adds the 7 new fields.
    let val = serde_json::to_value(&snap).expect("serialize MediaDiagnostics");
    assert_eq!(val.as_object().map(serde_json::Map::len), Some(15));
    assert!(val.get("streamCodec").is_some());
    assert!(val.get("codecName").is_some());
    assert!(val.get("hardware").is_some());
    assert!(val.get("lowLatency").is_some());
    assert!(val.get("decodedFrames").is_some());
    assert!(val.get("renderedFrames").is_some());
    assert!(val.get("droppedFrames").is_some());
    assert!(val.get("surfaceAttached").is_some());
    assert_eq!(val["inputDequeueRetries"].as_u64(), Some(3));
    assert_eq!(val["inputDequeueTimeouts"].as_u64(), Some(1));
    assert_eq!(val["inputDequeueErrors"].as_u64(), Some(2));
    assert_eq!(val["inputBufferTooSmall"].as_u64(), Some(1));
    assert_eq!(val["needKeyframeReturns"].as_u64(), Some(1));
    assert_eq!(val["inputDequeueMaxUs"].as_u64(), Some(4_200));
    assert!(val["decodeMaxUs"].as_u64().unwrap_or(0) >= 9_500);

    reset_media_diagnostics();
    let cleared = media_diagnostics();
    assert_eq!(cleared.input_dequeue_retries, 0);
    assert_eq!(cleared.input_dequeue_timeouts, 0);
    assert_eq!(cleared.input_dequeue_errors, 0);
    assert_eq!(cleared.input_buffer_too_small, 0);
    assert_eq!(cleared.need_keyframe_returns, 0);
    assert_eq!(cleared.input_dequeue_max_us, 0);
    assert_eq!(cleared.decode_max_us, 0);
}

#[test]
fn select_decoder_candidates_for_attempt_enforces_require_hardware_and_software_name_filter() {
    let cands = vec![
        CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.android.hevc.decoder".to_string(),
            hardware: true, // mislabeled software name must still be rejected under require_hardware
            low_latency: false,
            max_width: 3840,
            max_height: 2160,
            encoder: false,
            supports_vbr: true,
            supports_cbr: true,
        },
        CodecCandidate {
            codec: "av1".to_string(),
            name: "c2.google.av1.decoder".to_string(),
            hardware: false,
            low_latency: false,
            max_width: 3840,
            max_height: 2160,
            encoder: false,
            supports_vbr: true,
            supports_cbr: true,
        },
        CodecCandidate {
            codec: "h264".to_string(),
            name: "c2.qti.avc.decoder.low_latency".to_string(),
            hardware: true,
            low_latency: true,
            max_width: 4096,
            max_height: 2176,
            encoder: false,
            supports_vbr: true,
            supports_cbr: true,
        },
    ];

    assert!(select_decoder_candidates_for_attempt(Codec::Hevc, &cands, true, true).is_empty());
    assert!(select_decoder_candidates_for_attempt(Codec::Av1, &cands, true, true).is_empty());
    let h264_hw = select_decoder_candidates_for_attempt(Codec::H264, &cands, true, true);
    assert_eq!(h264_hw.len(), 1);
    assert_eq!(h264_hw[0].name, "c2.qti.avc.decoder.low_latency");
}

#[test]
fn probed_codec_evidence_snapshot_distinguishes_empty_hw_sw_and_disabled() {
    // 1. Empty candidates must not fabricate hardware acceleration.
    let empty = probed_codec_evidence_snapshot(&[], true, 1);
    let h264_enc = empty.encode_for(Codec::H264).unwrap();
    assert_eq!(h264_enc.acceleration, CodecAccelerationEvidence::Unverified);
    assert_eq!(h264_enc.reason, CodecRestrictionReason::UnknownCapability);
    let av1_enc = empty.encode_for(Codec::Av1).unwrap();
    assert_eq!(av1_enc.support, CodecSupportState::Unsupported);
    assert_eq!(av1_enc.reason, CodecRestrictionReason::NoImplementation);
    let av1_dec = empty.decode_for(Codec::Av1).unwrap();
    assert_eq!(av1_dec.support, CodecSupportState::Unknown);

    // 2. Real candidates with HW HEVC decode + SW H.264 decode + no AV1 decode.
    let cands = vec![
        CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.qti.hevc.decoder.low_latency".to_string(),
            hardware: true,
            low_latency: true,
            max_width: 4096,
            max_height: 2176,
            encoder: false,
            supports_vbr: true,
            supports_cbr: true,
        },
        CodecCandidate {
            codec: "h264".to_string(),
            name: "c2.android.avc.decoder".to_string(),
            hardware: false,
            low_latency: false,
            max_width: 1920,
            max_height: 1080,
            encoder: false,
            supports_vbr: true,
            supports_cbr: true,
        },
    ];
    let hw_on = probed_codec_evidence_snapshot(&cands, true, 2);
    assert_eq!(
        hw_on.decode_for(Codec::Hevc).unwrap().acceleration,
        CodecAccelerationEvidence::DeclaredHardware
    );
    assert_eq!(
        hw_on.decode_for(Codec::H264).unwrap().acceleration,
        CodecAccelerationEvidence::Software
    );
    assert_eq!(
        hw_on.decode_for(Codec::Av1).unwrap().support,
        CodecSupportState::Unsupported
    );

    // 3. Hardware decode disabled: HW-only HEVC reports HardwareDisabled, SW H.264 stays Supported(Software).
    let hw_off = probed_codec_evidence_snapshot(&cands, false, 3);
    let hevc_off = hw_off.decode_for(Codec::Hevc).unwrap();
    assert_eq!(hevc_off.support, CodecSupportState::Unsupported);
    assert_eq!(hevc_off.reason, CodecRestrictionReason::HardwareDisabled);
    let h264_off = hw_off.decode_for(Codec::H264).unwrap();
    assert_eq!(h264_off.support, CodecSupportState::Supported);
    assert_eq!(h264_off.acceleration, CodecAccelerationEvidence::Software);
}
