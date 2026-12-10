use rc_encode::Codec;

use crate::ndk_media::CodecCandidate;

use super::config::*;

fn make_cand(
    codec: &str,
    name: &str,
    hardware: bool,
    low_latency: bool,
    max_width: u32,
    max_height: u32,
    encoder: bool,
) -> CodecCandidate {
    CodecCandidate {
        codec: codec.to_string(),
        name: name.to_string(),
        hardware,
        low_latency,
        max_width,
        max_height,
        encoder,
        supports_vbr: true,
        supports_cbr: true,
    }
}

#[test]
fn fallback_plan_gates_low_latency_and_qp_floor_by_sdk_and_deduplicates() {
    let caps = HostEncoderCapabilities {
        supports_vbr: true,
        supports_cbr: true,
        supports_low_latency: true,
    };

    let plan_31 = build_encoder_fallback_plan(&caps, 31);
    assert_eq!(plan_31.len(), 5);
    assert_eq!(plan_31[0].tier_name, "vbr-full");
    assert!(plan_31[0].set_low_latency);
    assert!(plan_31[0].set_qp_floor);
    assert_eq!(plan_31[0].i_frame_interval_sec, LONG_GOP_INTERVAL_SEC);
    assert_eq!(plan_31[3].tier_name, "cbr-long-gop");
    assert!(plan_31[3].set_low_latency);
    assert_eq!(plan_31[4].tier_name, "minimal-safe");
    assert_eq!(plan_31[4].bitrate_mode, None);

    let plan_30 = build_encoder_fallback_plan(&caps, 30);
    assert!(plan_30[0].set_low_latency);
    assert!(!plan_30[0].set_qp_floor);

    let plan_29 = build_encoder_fallback_plan(&caps, 29);
    assert!(!plan_29[0].set_low_latency);
    assert!(!plan_29[0].set_qp_floor);
    assert!(!plan_29[3].set_low_latency);

    let cbr_only = HostEncoderCapabilities {
        supports_vbr: false,
        supports_cbr: true,
        supports_low_latency: false,
    };
    let cbr_plan = build_encoder_fallback_plan(&cbr_only, 33);
    assert_eq!(cbr_plan.len(), 2);
    assert_eq!(cbr_plan[0].tier_name, "cbr-long-gop");
    assert_eq!(cbr_plan[1].tier_name, "minimal-safe");

    let minimal_only = HostEncoderCapabilities {
        supports_vbr: false,
        supports_cbr: false,
        supports_low_latency: false,
    };
    let min_plan = build_encoder_fallback_plan(&minimal_only, 34);
    assert_eq!(min_plan.len(), 1);
    assert_eq!(min_plan[0].tier_name, "minimal-safe");
}

#[test]
fn select_encoder_candidates_strictly_gates_hw_hevc_and_allows_h264_fallback() {
    let all = vec![
        make_cand(
            "hevc",
            "c2.android.hevc.encoder",
            false,
            false,
            3840,
            2160,
            true,
        ),
        make_cand(
            "hevc",
            "c2.broken.tiny.hevc.encoder",
            true,
            true,
            320,
            240,
            true,
        ),
        make_cand("hevc", "c2.qti.hevc.decoder", true, true, 4096, 2176, false),
        make_cand(
            "hevc",
            "c2.qti.hevc.encoder.base",
            true,
            false,
            4096,
            2176,
            true,
        ),
        make_cand(
            "hevc",
            "c2.qti.hevc.encoder.ll",
            true,
            true,
            3840,
            2160,
            true,
        ),
        make_cand(
            "hevc",
            "c2.mtk.hevc.encoder.extra",
            true,
            false,
            1920,
            1080,
            true,
        ),
        make_cand(
            "h264",
            "c2.android.avc.encoder",
            false,
            false,
            1920,
            1080,
            true,
        ),
        make_cand("h264", "c2.qti.avc.encoder", true, true, 3840, 2160, true),
    ];

    // HEVC: strictly hardware >= 640x480, low_latency first, capped at 2, NO software/MIME fallback.
    let hevc = select_encoder_candidates(Codec::Hevc, &all);
    assert_eq!(hevc.len(), 2);
    assert_eq!(hevc[0].name, "c2.qti.hevc.encoder.ll");
    assert_eq!(hevc[1].name, "c2.qti.hevc.encoder.base");
    assert!(hevc.iter().all(|c| c.hardware && !c.name.is_empty()));

    // Software-only HEVC list must yield EMPTY (never silently encode software HEVC).
    let sw_only = vec![make_cand(
        "hevc",
        "c2.android.hevc.encoder",
        false,
        false,
        3840,
        2160,
        true,
    )];
    assert!(select_encoder_candidates(Codec::Hevc, &sw_only).is_empty());

    // H.264: hardware first, software second, generic MIME fallback last.
    let h264 = select_encoder_candidates(Codec::H264, &all);
    assert_eq!(h264.len(), 3);
    assert_eq!(h264[0].name, "c2.qti.avc.encoder");
    assert_eq!(h264[1].name, "c2.android.avc.encoder");
    assert!(h264[2].name.is_empty(), "generic MIME fallback at tail");

    // AV1 is never selected for Android host encoding.
    assert!(select_encoder_candidates(Codec::Av1, &all).is_empty());
}

#[test]
fn codec_candidate_legacy_json_defaults_vbr_and_cbr_to_true() {
    let raw = r#"[{"codec":"hevc","name":"c2.qti.hevc.encoder","hardware":true,"low_latency":false,"encoder":true}]"#;
    let parsed: Vec<CodecCandidate> = serde_json::from_str(raw).expect("parse legacy json");
    assert_eq!(parsed.len(), 1);
    assert!(parsed[0].supports_vbr);
    assert!(parsed[0].supports_cbr);
}

#[test]
fn host_bitrate_controller_clamps_peaks_steps_down_on_low_motion_and_wakes_on_burst() {
    let mut ctrl = HostBitrateController::new(8_000_000, 60, 0);
    assert_eq!(ctrl.applied_bps(), 8_000_000);

    // 1. Overshoot window (> 1.35x of 8Mbps = 10.8Mbps): 30 frames of 50KB over 500ms -> 24Mbps.
    let mut emitted = None;
    for i in 1..=30 {
        let t = (i * 500) / 30;
        if let Some(bps) = ctrl.on_encoded_frame(50_000, false, t) {
            emitted = Some(bps);
        }
    }
    let clamped = emitted.expect("overshoot must clamp bitrate");
    assert!((4_400_000..8_000_000).contains(&clamped));

    // 2. Recovery window (<= 1.05x effective ceiling): 30 frames of 10KB over 500ms -> 4.8Mbps.
    let mut recovered = None;
    for i in 1..=30 {
        let t = 500 + (i * 500) / 30;
        if let Some(bps) = ctrl.on_encoded_frame(10_000, false, t) {
            recovered = Some(bps);
        }
    }
    assert!(
        recovered.is_some_and(|b| b > clamped),
        "recovery window must step bitrate back up"
    );

    // 3. Reset & verify 1000ms idle tick drops to low-motion floor (25% = 2Mbps).
    ctrl.reset(8_000_000, 60, 2_000);
    assert!(ctrl.on_encoded_frame(1_000, true, 2_010).is_none());
    assert!(ctrl.on_idle_tick(2_900).is_none());
    let idle_bps = ctrl
        .on_idle_tick(3_050)
        .expect("idle tick after 1000ms must step down");
    assert_eq!(idle_bps, 2_000_000);

    // 4. IDR request must NOT spike bitrate back to ceiling.
    assert!(ctrl.on_idr_requested().is_none());
    assert_eq!(ctrl.applied_bps(), 2_000_000);

    // 5. Three rapid burst P-frames (>= 75% of ceiling/fps/8 = 12_500 bytes) wake back to ceiling.
    assert!(ctrl.on_encoded_frame(15_000, false, 3_100).is_none());
    assert!(ctrl.on_encoded_frame(15_000, false, 3_116).is_none());
    let wake = ctrl
        .on_encoded_frame(15_000, false, 3_132)
        .expect("3rd rapid burst P-frame must wake ceiling");
    assert_eq!(wake, 8_000_000);

    // 6. External set_ceiling updates applied_bps immediately and clears throttling.
    assert_eq!(ctrl.set_ceiling(4_000_000, 3_200), Some(4_000_000));
    assert_eq!(ctrl.set_ceiling(4_000_000, 3_250), None);
}

#[test]
fn prepend_csd_if_missing_handles_h264_hevc_and_vps_less_oem_hevc() {
    // H.264: CSD prepended when missing, skipped when already present.
    let h264_csd = vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E, 0, 0, 0, 1, 0x68, 0xCE];
    let h264_idr = vec![0, 0, 0, 1, 0x65, 0x88, 0x84];
    let out = prepend_csd_if_missing(h264_idr.clone(), Some(&h264_csd), Codec::H264);
    assert_eq!(out.len(), h264_csd.len() + h264_idr.len());
    assert!(out.starts_with(&h264_csd));
    let out_again = prepend_csd_if_missing(out.clone(), Some(&h264_csd), Codec::H264);
    assert_eq!(
        out_again, out,
        "must not duplicate SPS/PPS when already present"
    );

    // HEVC with VPS+SPS+PPS cached CSD.
    let hevc_vps = [0, 0, 0, 1, 0x40, 0x01, 0x0C];
    let hevc_sps = [0, 0, 0, 1, 0x42, 0x01, 0x01];
    let hevc_pps = [0, 0, 0, 1, 0x44, 0x01, 0xC1];
    let hevc_idr = [0, 0, 0, 1, 0x26, 0x01, 0xAF];
    let mut full_csd = Vec::new();
    full_csd.extend_from_slice(&hevc_vps);
    full_csd.extend_from_slice(&hevc_sps);
    full_csd.extend_from_slice(&hevc_pps);

    let hevc_prepended = prepend_csd_if_missing(hevc_idr.to_vec(), Some(&full_csd), Codec::Hevc);
    assert!(hevc_prepended.starts_with(&full_csd));
    let hevc_dedup = prepend_csd_if_missing(hevc_prepended.clone(), Some(&full_csd), Codec::Hevc);
    assert_eq!(hevc_dedup, hevc_prepended);

    // OEM HEVC that omits VPS from BOTH CSD and IDR: must NOT duplicate SPS/PPS!
    let mut vps_less_csd = Vec::new();
    vps_less_csd.extend_from_slice(&hevc_sps);
    vps_less_csd.extend_from_slice(&hevc_pps);
    let mut vps_less_idr = vps_less_csd.clone();
    vps_less_idr.extend_from_slice(&hevc_idr);
    let kept = prepend_csd_if_missing(vps_less_idr.clone(), Some(&vps_less_csd), Codec::Hevc);
    assert_eq!(
        kept, vps_less_idr,
        "VPS-less OEM HEVC frame already containing SPS+PPS must not be duplicated"
    );
}

#[test]
fn compute_safe_pts_delta_us_clamps_valid_and_rejects_skewed() {
    assert_eq!(compute_safe_pts_delta_us(990_000, 1_000_000), -10_000);
    assert_eq!(compute_safe_pts_delta_us(1_000_000, 1_000_000), 0);
    assert_eq!(compute_safe_pts_delta_us(0, 1_000_000), 0);
    assert_eq!(compute_safe_pts_delta_us(1_005_000, 1_000_000), 0);
    assert_eq!(compute_safe_pts_delta_us(100, 2_000_000), 0);
    assert_eq!(align_even_dimension(1), 2);
    assert_eq!(align_even_dimension(1081), 1080);
    assert_eq!(align_even_dimension(2400), 2400);
}

#[test]
fn ndk_encoder_control_and_idr_throttle_behave_without_storms_or_drops() {
    use std::time::{Duration, Instant};

    use super::surface::{IdrThrottleState, NdkEncoderControl, NATIVE_IDR_COOLDOWN};

    let ctrl = NdkEncoderControl::new();
    assert!(!ctrl.is_stopped());
    assert_eq!(ctrl.take_pending_bitrate(), None);
    assert!(!ctrl.take_pending_idr());

    ctrl.set_bitrate(0);
    assert_eq!(ctrl.take_pending_bitrate(), None);
    ctrl.set_bitrate(4_000_000);
    ctrl.set_bitrate(6_500_000);
    assert_eq!(ctrl.take_pending_bitrate(), Some(6_500_000));
    assert_eq!(ctrl.take_pending_bitrate(), None);

    ctrl.request_idr();
    ctrl.request_idr();
    assert!(ctrl.take_pending_idr());
    assert!(!ctrl.take_pending_idr());

    ctrl.request_stop();
    assert!(ctrl.is_stopped());

    let t0 = Instant::now();
    let mut throttle = IdrThrottleState::new();
    assert!(throttle.request(t0), "first IDR fires immediately");
    // Cooldown requests defer instead of firing or dropping.
    assert!(!throttle.request(t0 + Duration::from_millis(50)));
    assert!(!throttle.request(t0 + Duration::from_millis(120)));
    assert!(!throttle.flush_deferred(t0 + Duration::from_millis(300)));
    // Once cooldown elapses, deferred IDR fires exactly once.
    assert!(throttle.flush_deferred(t0 + NATIVE_IDR_COOLDOWN));
    assert!(!throttle.flush_deferred(t0 + NATIVE_IDR_COOLDOWN + Duration::from_millis(10)));

    // Keyframe arrival satisfies older deferred request without wiping a newer one.
    let t1 = t0 + Duration::from_secs(1);
    assert!(throttle.request(t1));
    assert!(!throttle.request(t1 + Duration::from_millis(100)));
    throttle.on_keyframe_emitted(t1 + Duration::from_millis(80));
    assert!(
        throttle.flush_deferred(t1 + NATIVE_IDR_COOLDOWN),
        "keyframe older than deferred_at must not erase newer deferred request"
    );

    let t2 = t1 + Duration::from_secs(1);
    assert!(throttle.request(t2));
    assert!(!throttle.request(t2 + Duration::from_millis(50)));
    throttle.on_keyframe_emitted(t2 + Duration::from_millis(60));
    assert!(
        !throttle.flush_deferred(t2 + NATIVE_IDR_COOLDOWN),
        "keyframe arriving after deferred_at satisfies pending IDR"
    );
}

#[cfg(not(target_os = "android"))]
#[test]
fn native_surface_slot_handles_both_teardown_orders_and_aba_isolation() {
    use std::sync::Arc;

    use super::surface::*;
    use crate::host_android::{host_queue_test_lock, reset_host_queues};

    let _guard = host_queue_test_lock();
    reset_host_queues();

    // Non-Android host target refuses enabling native NDK encoder.
    #[cfg(not(target_os = "android"))]
    {
        assert!(!set_native_host_encoder_enabled(true));
        assert!(!is_native_host_encoder_enabled());
    }

    // Order A: Capture drops BEFORE Encoder -> mark_surface_detached returns true once,
    // subsequent encoder take returns should_emit_detach=false.
    let g1 = allocate_surface_generation();
    let ctrl1 = Arc::new(NdkEncoderControl::new());
    publish_native_surface(
        g1,
        AcquiredWindow::from_test_token(101).unwrap(),
        1080,
        2400,
        Codec::Hevc,
        Arc::clone(&ctrl1),
    );
    // Codec mismatch must NOT claim the HEVC surface.
    assert!(claim_pending_native_attach(Codec::H264).is_none());
    let attach = claim_pending_native_attach(Codec::Hevc).expect("claim HEVC surface");
    assert_eq!(attach.generation, g1);
    assert_eq!((attach.width, attach.height), (1080, 2400));
    // Second claim returns None.
    assert!(claim_pending_native_attach(Codec::Hevc).is_none());

    assert!(mark_surface_detached(g1));
    assert!(!mark_surface_detached(g1));
    let (win1, should_detach1) = take_native_surface_for_generation(g1);
    assert_eq!(win1.expect("owned window returned").test_token(), 101);
    assert!(!should_detach1, "already detached by capture drop");

    // Order B: Encoder drops BEFORE Capture (`HostPipeline::drop` order) ->
    // encoder take returns should_emit_detach=true once, subsequent capture drop sees false.
    let g2 = allocate_surface_generation();
    let ctrl2 = Arc::new(NdkEncoderControl::new());
    publish_native_surface(
        g2,
        AcquiredWindow::from_test_token(202).unwrap(),
        1920,
        1080,
        Codec::H264,
        Arc::clone(&ctrl2),
    );
    assert!(claim_pending_native_attach(Codec::H264).is_some());
    let (win2, should_detach2) = take_native_surface_for_generation(g2);
    assert_eq!(win2.expect("owned window returned").test_token(), 202);
    assert!(should_detach2, "encoder drop must emit DetachSurface once");
    assert!(
        !mark_surface_detached(g2),
        "capture drop after encoder drop must not double-emit"
    );

    // Unclaimed encoder drop must NOT emit DetachSurface.
    let g3 = allocate_surface_generation();
    publish_native_surface(
        g3,
        AcquiredWindow::from_test_token(303).unwrap(),
        1280,
        720,
        Codec::H264,
        Arc::new(NdkEncoderControl::new()),
    );
    let (win3, should_detach3) = take_native_surface_for_generation(g3);
    assert!(win3.is_some());
    assert!(!should_detach3);

    // ABA isolation: G5 supersedes G4 -> G4 drop must not touch G5.
    let g4 = allocate_surface_generation();
    let g5 = allocate_surface_generation();
    publish_native_surface(
        g4,
        AcquiredWindow::from_test_token(404).unwrap(),
        1080,
        1920,
        Codec::H264,
        Arc::new(NdkEncoderControl::new()),
    );
    assert!(claim_pending_native_attach(Codec::H264).is_some());
    publish_native_surface(
        g5,
        AcquiredWindow::from_test_token(505).unwrap(),
        720,
        1280,
        Codec::H264,
        Arc::new(NdkEncoderControl::new()),
    );
    let (stale_win, stale_detach) = take_native_surface_for_generation(g4);
    assert!(stale_win.is_none());
    assert!(!stale_detach);
    assert!(claim_pending_native_attach(Codec::H264).is_some_and(|a| a.generation == g5));

    // Diagnostics snapshot round-trip.
    reset_host_encoder_diagnostics();
    record_host_encoder_started(
        "ndk_surface",
        "hevc",
        "c2.qti.hevc.encoder",
        "vbr-full",
        1080,
        2400,
        60,
        g5,
        8_000_000,
    );
    record_host_encoder_bitrate(6_000_000, 8_000_000);
    record_host_encoder_frame(true);
    record_host_encoder_frame(false);
    record_host_encoder_drop();
    record_host_encoder_idr_request();
    record_host_encoder_error();
    let snap = host_encoder_diagnostics_snapshot();
    assert_eq!(snap.mode, "ndk_surface");
    assert_eq!(snap.codec, "hevc");
    assert_eq!(snap.encoder_name, "c2.qti.hevc.encoder");
    assert_eq!(snap.profile_tier, "vbr-full");
    assert_eq!((snap.width, snap.height, snap.fps), (1080, 2400, 60));
    assert_eq!(snap.surface_generation, g5);
    assert_eq!(snap.applied_bitrate_bps, 6_000_000);
    assert_eq!(snap.effective_ceiling_bps, 8_000_000);
    assert_eq!(snap.encoded_frames, 2);
    assert_eq!(snap.keyframes, 1);
    assert_eq!(snap.dropped_frames, 1);
    assert_eq!(snap.idr_requests, 1);
    assert_eq!(snap.codec_errors, 1);

    reset_host_queues();
}

#[test]
fn encode_native_frame_payload_distinguishes_hevc_fallback_h264_fatal_and_normal_packets() {
    use std::sync::Arc;

    use rc_capture::{CapturedFrame, FrameTexture};
    use rc_types::{CaptureSeq, CpuFrame, Error, FrameKind, PixelFormat, Timestamp};

    use crate::host_android::{AndroidEncodedPacket, NativeEncoderFailedSentinel};

    let make_frame = |guard: Arc<dyn std::any::Any + Send + Sync>| CapturedFrame {
        texture: FrameTexture::Cpu(CpuFrame {
            width: 1,
            height: 1,
            format: PixelFormat::Bgra8,
            stride: 4,
            data: vec![0; 4],
        }),
        timestamp: Timestamp(12_345),
        dirty: None,
        seq: CaptureSeq(1),
        is_repeat: false,
        resource_guard: Some(guard),
    };

    // 1. NativeEncoderFailedSentinel: HEVC -> non-fatal Timeout (trips 15-tick H.264 fallback).
    let hevc_err = super::encode_native_frame_payload(
        Codec::Hevc,
        &make_frame(Arc::new(NativeEncoderFailedSentinel)),
    )
    .expect_err("HEVC sentinel must return Timeout");
    assert!(matches!(hevc_err, Error::Timeout(_)));
    assert!(!hevc_err.is_fatal());

    // 2. NativeEncoderFailedSentinel: H.264 -> fatal Encoder error (clean pipeline teardown).
    let h264_err = super::encode_native_frame_payload(
        Codec::H264,
        &make_frame(Arc::new(NativeEncoderFailedSentinel)),
    )
    .expect_err("H.264 sentinel must return fatal Encoder error");
    assert!(matches!(h264_err, Error::Encoder(_)));
    assert!(h264_err.is_fatal());

    // 3. Normal AndroidEncodedPacket round-trip.
    let pkt = AndroidEncodedPacket {
        data: vec![0, 0, 0, 1, 0x65, 0xAA],
        is_keyframe: true,
        timestamp_us: 12_345,
    };
    let encoded = super::encode_native_frame_payload(Codec::H264, &make_frame(Arc::new(pkt)))
        .expect("normal packet must encode cleanly");
    assert!(encoded.is_keyframe);
    assert_eq!(encoded.kind, FrameKind::Idr);
    assert_eq!(encoded.data, vec![0, 0, 0, 1, 0x65, 0xAA]);
    assert_eq!(encoded.encode_done_ts, Timestamp(12_345));
}
