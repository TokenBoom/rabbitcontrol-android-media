use super::*;

static TEST_QUEUE_LOCK: Mutex<()> = Mutex::new(());

fn sample_packet(tag: u8, is_keyframe: bool) -> Vec<u8> {
    vec![0, 0, 0, 1, if is_keyframe { 0x65 } else { 0x41 }, tag]
}

#[test]
fn host_capture_and_passthrough_encode_roundtrip() {
    let _guard = TEST_QUEUE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_host_queues();
    let cfg = PipelineConfig {
        resolution: Resolution::new(1080, 2400),
        fps: 60,
        bitrate_bps: 8_000_000,
        ..PipelineConfig::default()
    };
    let mut cap = AndroidCaptureBackend::new(&cfg);
    let cmds = drain_host_encoder_commands();
    assert!(matches!(
        cmds.first(),
        Some(HostEncoderCommand::Start {
            width: 1080,
            height: 2400,
            fps: 60,
            bitrate_bps: 8_000_000
        })
    ));

    // 启动瞬间旧编码器残留的尾 P 帧应被丢弃，直到首张真 IDR 到达。
    push_host_encoded_frame(sample_packet(1, false), false);
    assert!(cap
        .next_frame(Duration::from_millis(1))
        .expect("next_frame ok")
        .is_none());

    let payload = sample_packet(2, true);
    push_host_encoded_frame(payload.clone(), true);
    let frame = cap
        .next_frame(Duration::from_millis(50))
        .expect("next_frame ok")
        .expect("frame present");

    let mut enc = AndroidPassthroughEncoder;
    assert!(enc.is_pre_encoded_passthrough());
    let encoded = enc
        .encode(&frame, false, Timestamp(u32::MAX))
        .expect("encode ok");
    assert!(encoded.is_keyframe);
    assert_eq!(encoded.kind, FrameKind::Idr);
    assert_eq!(encoded.data, payload);

    // 即使外部传入 force_idr=true 给 P 帧，AndroidPassthroughEncoder::encode 也不得直接追加 RequestIdr
    // （所有透传关键帧请求必须统一走 Encoder::request_idr() 节流入口）。
    let p_payload = sample_packet(3, false);
    push_host_encoded_frame(p_payload.clone(), false);
    let p_frame = cap
        .next_frame(Duration::from_millis(50))
        .expect("next_frame p ok")
        .expect("p frame present");
    let _ = drain_host_encoder_commands();
    let p_encoded = enc
        .encode(&p_frame, true, Timestamp(u32::MAX))
        .expect("encode p ok");
    assert!(!p_encoded.is_keyframe);
    assert!(
        drain_host_encoder_commands_at(Instant::now() + REQUEST_IDR_COOLDOWN).is_empty(),
        "encode(force_idr=true) 不得产生额外或延迟 RequestIdr"
    );

    drop(cap);
    let stop_cmds = drain_host_encoder_commands();
    assert!(matches!(stop_cmds.last(), Some(HostEncoderCommand::Stop)));
}

#[test]
fn frame_queue_overflow_drops_gop_atomically_and_recovers_on_keyframe() {
    let _guard = TEST_QUEUE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_host_queues();
    let t0 = Instant::now();

    // 填满 MAX_FRAME_QUEUE (16) 个纯 P 帧（模拟 IDR 已被消费，后续 16 个 P 帧排队）
    for i in 0..MAX_FRAME_QUEUE as u8 {
        push_host_encoded_frame_at(sample_packet(i, false), false, t0);
    }
    assert!(drain_host_encoder_commands_at(t0).is_empty());

    // 第 17 个 P 帧触发溢队：清空全部非关键帧 + 置 drop_until_keyframe + 仅下发 1 次 RequestIdr
    push_host_encoded_frame_at(sample_packet(99, false), false, t0);
    // 冷却期内连续又来 5 个 P 帧：全部丢弃且不会再产生重复 RequestIdr 风暴
    for i in 100..105u8 {
        push_host_encoded_frame_at(
            sample_packet(i, false),
            false,
            t0 + Duration::from_millis(20),
        );
    }

    {
        let fq = frame_queue().0.lock().unwrap_or_else(|e| e.into_inner());
        assert!(fq.packets.is_empty(), "溢队清空非关键帧后队列必须为空");
        assert!(fq.drop_until_keyframe);
    }
    let cmds = drain_host_encoder_commands_at(t0 + Duration::from_millis(20));
    assert_eq!(cmds.len(), 1);
    assert!(matches!(cmds[0], HostEncoderCommand::RequestIdr));

    // 新 IDR 到达：立即解除 drop_until_keyframe 并恢复后续 P 帧正常入队，且消警冷却期延迟请求
    let t_idr = t0 + Duration::from_millis(40);
    push_host_encoded_frame_at(sample_packet(200, true), true, t_idr);
    push_host_encoded_frame_at(sample_packet(201, false), false, t_idr);

    {
        let fq = frame_queue().0.lock().unwrap_or_else(|e| e.into_inner());
        assert!(!fq.drop_until_keyframe);
        assert_eq!(fq.packets.len(), 2);
        assert!(fq.packets[0].is_keyframe);
        assert_eq!(fq.packets[0].data[5], 200);
        assert!(!fq.packets[1].is_keyframe);
        assert_eq!(fq.packets[1].data[5], 201);
    }
    // 新 IDR 已消警，冷却期过后不应再多发一次多余 RequestIdr
    assert!(drain_host_encoder_commands_at(t0 + Duration::from_secs(1)).is_empty());
}

#[test]
fn frame_queue_overflow_trims_superseded_gop_when_newer_keyframe_exists() {
    let _guard = TEST_QUEUE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_host_queues();
    let t0 = Instant::now();

    // 队头为旧 GOP 4 帧 P，随后包含新 IDR（idx=4）与 11 帧新 P，总计 16 帧
    for i in 0..4u8 {
        push_host_encoded_frame_at(sample_packet(i, false), false, t0);
    }
    push_host_encoded_frame_at(sample_packet(10, true), true, t0);
    for i in 11..22u8 {
        push_host_encoded_frame_at(sample_packet(i, false), false, t0);
    }

    // 第 17 帧新 P 到达：只应裁掉前 4 帧旧 GOP，保留完整新 GOP [IDR(10), P(11..22)] 且零 RequestIdr
    push_host_encoded_frame_at(sample_packet(22, false), false, t0);
    {
        let fq = frame_queue().0.lock().unwrap_or_else(|e| e.into_inner());
        assert!(!fq.drop_until_keyframe);
        assert_eq!(fq.packets.len(), 13);
        assert!(fq.packets[0].is_keyframe);
        assert_eq!(fq.packets[0].data[5], 10);
        assert_eq!(fq.packets.back().unwrap().data[5], 22);
    }
    assert!(drain_host_encoder_commands_at(t0).is_empty());
}

#[test]
fn frame_queue_overflow_preserves_front_keyframe_or_replaces_on_incoming_keyframe() {
    let _guard = TEST_QUEUE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_host_queues();
    let t0 = Instant::now();

    // 1) [IDR(1), P(2..16)] 满队后来新 P(17)：保留队首 IDR(1)、清空 P(2..16)、置 drop_until_keyframe 并发 1 次 RequestIdr
    push_host_encoded_frame_at(sample_packet(1, true), true, t0);
    for i in 2..=MAX_FRAME_QUEUE as u8 {
        push_host_encoded_frame_at(sample_packet(i, false), false, t0);
    }
    push_host_encoded_frame_at(sample_packet(17, false), false, t0);
    {
        let fq = frame_queue().0.lock().unwrap_or_else(|e| e.into_inner());
        assert!(fq.drop_until_keyframe);
        assert_eq!(fq.packets.len(), 1);
        assert!(fq.packets[0].is_keyframe);
        assert_eq!(fq.packets[0].data[5], 1);
    }
    assert_eq!(drain_host_encoder_commands_at(t0).len(), 1);

    // 2) 满队时直接来新 IDR(99)：清空旧包直接入队新 IDR，零额外 RequestIdr
    reset_host_queues();
    for i in 0..MAX_FRAME_QUEUE as u8 {
        push_host_encoded_frame_at(sample_packet(i, false), false, t0);
    }
    push_host_encoded_frame_at(sample_packet(99, true), true, t0);
    {
        let fq = frame_queue().0.lock().unwrap_or_else(|e| e.into_inner());
        assert!(!fq.drop_until_keyframe);
        assert_eq!(fq.packets.len(), 1);
        assert!(fq.packets[0].is_keyframe);
        assert_eq!(fq.packets[0].data[5], 99);
    }
    assert!(drain_host_encoder_commands_at(t0).is_empty());
}

#[test]
fn request_idr_throttles_deduplicates_and_flushes_deferred_after_cooldown() {
    let _guard = TEST_QUEUE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_host_queues();
    let t0 = Instant::now();

    // 同刻多次 RequestIdr 严格去重为 1 条
    push_encoder_command_at(HostEncoderCommand::RequestIdr, t0);
    push_encoder_command_at(HostEncoderCommand::RequestIdr, t0);
    let first = drain_host_encoder_commands_at(t0);
    assert_eq!(first.len(), 1);
    assert!(matches!(first[0], HostEncoderCommand::RequestIdr));

    // 冷却期内（50ms）新来的 RequestIdr 不立即下发，但记入 idr_deferred，不会静默丢失
    push_encoder_command_at(
        HostEncoderCommand::RequestIdr,
        t0 + Duration::from_millis(50),
    );
    assert!(drain_host_encoder_commands_at(t0 + Duration::from_millis(200)).is_empty());

    // 冷却期满（350ms）即使画面静止无新帧，poll drain 也会自动刷出那条延迟的 RequestIdr
    let flushed = drain_host_encoder_commands_at(t0 + REQUEST_IDR_COOLDOWN);
    assert_eq!(flushed.len(), 1);
    assert!(matches!(flushed[0], HostEncoderCommand::RequestIdr));

    // SetBitrate 连续更新自动合并为最新值，避免挤占命令队列
    push_encoder_command_at(HostEncoderCommand::SetBitrate { bps: 4_000_000 }, t0);
    push_encoder_command_at(HostEncoderCommand::SetBitrate { bps: 6_000_000 }, t0);
    let bitrate_cmds = drain_host_encoder_commands_at(t0 + REQUEST_IDR_COOLDOWN);
    assert_eq!(bitrate_cmds.len(), 1);
    assert!(matches!(
        bitrate_cmds[0],
        HostEncoderCommand::SetBitrate { bps: 6_000_000 }
    ));
}

#[test]
fn host_input_injector_enqueues_events() {
    let _guard = TEST_QUEUE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_host_queues();
    let mut inj = AndroidInputInjector;
    inj.inject(&[
        InputEvent::MouseMove { x: 100, y: 200 },
        InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        },
        InputEvent::Sync,
    ])
    .expect("inject ok");
    let drained = drain_host_input_events();
    assert_eq!(drained.len(), 2);
    assert!(matches!(
        drained[0],
        HostInputCommand::MouseMove { x: 100, y: 200 }
    ));
    assert!(matches!(
        drained[1],
        HostInputCommand::MouseButton {
            button: 0,
            pressed: true
        }
    ));
}

#[test]
fn host_input_injector_maps_mouse_wheel_pixel_events() {
    let _guard = TEST_QUEUE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_host_queues();
    let mut inj = AndroidInputInjector;
    inj.inject(&[
        InputEvent::MouseWheelPixel { dx: 0, dy: -48 },
        InputEvent::MouseWheelPixel { dx: 12, dy: 0 },
        InputEvent::MouseWheelPixel { dx: -48, dy: 5 },
    ])
    .expect("inject ok");
    let drained = drain_host_input_events();
    assert_eq!(drained.len(), 4);
    assert!(matches!(
        drained[0],
        HostInputCommand::MouseWheel {
            delta: -2,
            horizontal: false
        }
    ));
    assert!(matches!(
        drained[1],
        HostInputCommand::MouseWheel {
            delta: -1,
            horizontal: true
        }
    ));
    assert!(matches!(
        drained[2],
        HostInputCommand::MouseWheel {
            delta: 1,
            horizontal: false
        }
    ));
    assert!(matches!(
        drained[3],
        HostInputCommand::MouseWheel {
            delta: 2,
            horizontal: true
        }
    ));
}
