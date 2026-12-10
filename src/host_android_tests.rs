use super::*;

fn sample_packet(tag: u8, is_keyframe: bool) -> Vec<u8> {
    vec![0, 0, 0, 1, if is_keyframe { 0x65 } else { 0x41 }, tag]
}

#[test]
fn host_capture_and_passthrough_encode_roundtrip() {
    let _guard = host_queue_test_lock();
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
            bitrate_bps: 8_000_000,
            codec: "h264",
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

    let mut enc = AndroidPassthroughEncoder::new(Codec::H264);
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
    let _guard = host_queue_test_lock();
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
    let _guard = host_queue_test_lock();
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
    let _guard = host_queue_test_lock();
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
    let _guard = host_queue_test_lock();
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
    let _guard = host_queue_test_lock();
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
fn host_input_injector_coalesces_adjacent_mouse_move_without_reordering() {
    let _guard = host_queue_test_lock();
    reset_host_queues();
    let t0 = Instant::now();

    inject_input_events_at(
        &[
            InputEvent::MouseMove { x: 10, y: 20 },
            InputEvent::MouseMove { x: 30, y: 40 },
            InputEvent::MouseMove { x: 100, y: 200 },
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
            InputEvent::MouseMove { x: 110, y: 210 },
            InputEvent::MouseMove { x: 120, y: 220 },
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            },
            InputEvent::MouseMove { x: 300, y: 400 },
            InputEvent::MouseWheel {
                delta: -1,
                horizontal: false,
            },
            InputEvent::MouseMove { x: 500, y: 600 },
            InputEvent::Key {
                scancode: 0x1E,
                pressed: true,
                modifiers: 0,
            },
            InputEvent::MouseMove { x: 700, y: 800 },
            InputEvent::MouseMove { x: 710, y: 810 },
        ],
        t0,
    );

    let drained = drain_host_input_events();
    assert_eq!(drained.len(), 9);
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
    assert!(matches!(
        drained[2],
        HostInputCommand::MouseMove { x: 120, y: 220 }
    ));
    assert!(matches!(
        drained[3],
        HostInputCommand::MouseButton {
            button: 0,
            pressed: false
        }
    ));
    assert!(matches!(
        drained[4],
        HostInputCommand::MouseMove { x: 300, y: 400 }
    ));
    assert!(matches!(
        drained[5],
        HostInputCommand::MouseWheel {
            delta: -1,
            horizontal: false
        }
    ));
    assert!(matches!(
        drained[6],
        HostInputCommand::MouseMove { x: 500, y: 600 }
    ));
    assert!(matches!(
        drained[7],
        HostInputCommand::Key {
            scancode: 0x1E,
            pressed: true,
            modifiers: 0
        }
    ));
    assert!(matches!(
        drained[8],
        HostInputCommand::MouseMove { x: 710, y: 810 }
    ));

    // 队满 256 且队尾为 MouseMove 时，新 MouseMove 应原地覆盖且绝不误淘汰队首关键事件。
    reset_host_queues();
    inject_input_events_at(
        &[InputEvent::Key {
            scancode: 0x01,
            pressed: true,
            modifiers: 0,
        }],
        t0,
    );
    for i in 0..(MAX_INPUT_QUEUE - 2) {
        inject_input_events_at(
            &[InputEvent::Key {
                scancode: (i as u16) + 2,
                pressed: false,
                modifiers: 0,
            }],
            t0,
        );
    }
    inject_input_events_at(&[InputEvent::MouseMove { x: 1, y: 1 }], t0);
    inject_input_events_at(&[InputEvent::MouseMove { x: 9, y: 9 }], t0);

    let full = drain_host_input_events();
    assert_eq!(full.len(), MAX_INPUT_QUEUE);
    assert!(matches!(
        full.first(),
        Some(HostInputCommand::Key {
            scancode: 0x01,
            pressed: true,
            modifiers: 0
        })
    ));
    assert!(matches!(
        full.last(),
        Some(HostInputCommand::MouseMove { x: 9, y: 9 })
    ));
}

#[test]
fn host_input_injector_accumulates_sub_line_wheel_pixels_without_amplification() {
    let _guard = host_queue_test_lock();
    reset_host_queues();
    let t0 = Instant::now();

    // 1px~23px 微增量不得被 signum() 放大；跨多次 drain 轮询持续累加，满 24px 才输出 1 行。
    for step in 0..5 {
        let now = t0 + Duration::from_millis(step * 16);
        inject_input_events_at(&[InputEvent::MouseWheelPixel { dx: 0, dy: -4 }], now);
        assert!(
            drain_host_input_events().is_empty(),
            "累计 {}px (<24px) 不应提前产生整行滚轮",
            (step + 1) * 4
        );
    }

    // 中间混入 MouseMove / Sync / 零增量事件不得冲掉未满行余数。
    inject_input_events_at(
        &[
            InputEvent::MouseMove { x: 500, y: 500 },
            InputEvent::Sync,
            InputEvent::MouseWheelPixel { dx: 0, dy: 0 },
            InputEvent::MouseWheel {
                delta: 0,
                horizontal: false,
            },
            InputEvent::MouseWheelPixel { dx: 0, dy: -4 },
        ],
        t0 + Duration::from_millis(96),
    );
    let drained = drain_host_input_events();
    assert_eq!(drained.len(), 2);
    assert!(matches!(
        drained[0],
        HostInputCommand::MouseMove { x: 500, y: 500 }
    ));
    assert!(matches!(
        drained[1],
        HostInputCommand::MouseWheel {
            delta: -1,
            horizontal: false
        }
    ));
}

#[test]
fn host_input_injector_resets_wheel_accumulator_on_reversal_timeout_and_non_scroll() {
    let _guard = host_queue_test_lock();
    reset_host_queues();
    let t0 = Instant::now();

    // 1. 反向立即清零旧余数，确保掉头跟手无滞后
    inject_input_events_at(&[InputEvent::MouseWheelPixel { dx: 0, dy: 20 }], t0);
    assert!(drain_host_input_events().is_empty());
    inject_input_events_at(
        &[InputEvent::MouseWheelPixel { dx: 0, dy: -24 }],
        t0 + Duration::from_millis(16),
    );
    let rev = drain_host_input_events();
    assert_eq!(rev.len(), 1);
    assert!(matches!(
        rev[0],
        HostInputCommand::MouseWheel {
            delta: -1,
            horizontal: false
        }
    ));

    // 2. 静置超时（>= 300ms）后旧余数清零，避免隔一段时间微动突然跳滚
    let t_timeout = t0 + Duration::from_millis(100);
    inject_input_events_at(&[InputEvent::MouseWheelPixel { dx: 0, dy: 20 }], t_timeout);
    assert!(drain_host_input_events().is_empty());
    inject_input_events_at(
        &[InputEvent::MouseWheelPixel { dx: 0, dy: 6 }],
        t_timeout + WHEEL_ACCUM_RESET_TIMEOUT,
    );
    assert!(drain_host_input_events().is_empty());

    // 3. 离散非零 MouseWheel / 点击 / 按键 / 锁屏边界均清零旧余数
    let t_discrete = t_timeout + Duration::from_secs(1);
    inject_input_events_at(&[InputEvent::MouseWheelPixel { dx: 0, dy: 20 }], t_discrete);
    inject_input_events_at(
        &[InputEvent::MouseWheel {
            delta: 1,
            horizontal: false,
        }],
        t_discrete + Duration::from_millis(10),
    );
    inject_input_events_at(
        &[InputEvent::MouseWheelPixel { dx: 0, dy: 6 }],
        t_discrete + Duration::from_millis(20),
    );
    let after_discrete = drain_host_input_events();
    assert!(matches!(
        after_discrete.as_slice(),
        [HostInputCommand::MouseWheel {
            delta: 1,
            horizontal: false
        }]
    ));

    let t1 = t_discrete + Duration::from_secs(1);
    inject_input_events_at(&[InputEvent::MouseWheelPixel { dx: 0, dy: 20 }], t1);
    inject_input_events_at(
        &[InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        }],
        t1 + Duration::from_millis(10),
    );
    inject_input_events_at(
        &[InputEvent::MouseWheelPixel { dx: 0, dy: 6 }],
        t1 + Duration::from_millis(20),
    );
    let after_btn = drain_host_input_events();
    assert_eq!(after_btn.len(), 1);
    assert!(matches!(
        after_btn[0],
        HostInputCommand::MouseButton {
            button: 0,
            pressed: true
        }
    ));

    let t2 = t1 + Duration::from_secs(1);
    inject_input_events_at(&[InputEvent::MouseWheelPixel { dx: 0, dy: 20 }], t2);
    inject_input_events_at(
        &[InputEvent::Key {
            scancode: 0x1E,
            pressed: true,
            modifiers: 0,
        }],
        t2 + Duration::from_millis(10),
    );
    inject_input_events_at(
        &[InputEvent::MouseWheelPixel { dx: 0, dy: 6 }],
        t2 + Duration::from_millis(20),
    );
    let after_key = drain_host_input_events();
    assert_eq!(after_key.len(), 1);
    assert!(matches!(
        after_key[0],
        HostInputCommand::Key {
            scancode: 0x1E,
            pressed: true,
            modifiers: 0
        }
    ));

    let t3 = t2 + Duration::from_secs(1);
    inject_input_events_at(&[InputEvent::MouseWheelPixel { dx: 0, dy: 20 }], t3);
    push_lock_screen();
    inject_input_events_at(
        &[InputEvent::MouseWheelPixel { dx: 0, dy: 6 }],
        t3 + Duration::from_millis(10),
    );
    let after_lock = drain_host_input_events();
    assert_eq!(after_lock.len(), 1);
    assert!(matches!(after_lock[0], HostInputCommand::LockScreen));
}

#[test]
fn host_input_injector_filters_cross_axis_wheel_jitter_and_handles_axis_switch() {
    let _guard = host_queue_test_lock();
    reset_host_queues();
    let t0 = Instant::now();

    // 30 次纵向滚动伴随持续 +1px 横向手部漂移（总 dx=+30px，总 dy=-180px）：
    // 副轴抖动被主轴过滤完全拦截，仅输出合并后的纵向 -7 行（余 -12px），零横向打断。
    for i in 0..30 {
        inject_input_events_at(
            &[InputEvent::MouseWheelPixel { dx: 1, dy: -6 }],
            t0 + Duration::from_millis(i * 8),
        );
    }
    // 45° 等值惯性尾帧（dx=1, dy=-1）沿用当前纵向主轴，不泄漏横向事件。
    inject_input_events_at(
        &[InputEvent::MouseWheelPixel { dx: 1, dy: -1 }],
        t0 + Duration::from_millis(250),
    );
    let drained = drain_host_input_events();
    assert_eq!(drained.len(), 1);
    assert!(matches!(
        drained[0],
        HostInputCommand::MouseWheel {
            delta: -7,
            horizontal: false
        }
    ));

    // 主动切向横向滚动（含轻微纵向抖动）应顺利输出横向指令并清空纵向旧余数。
    let t1 = t0 + Duration::from_millis(280);
    inject_input_events_at(
        &[
            InputEvent::MouseWheelPixel { dx: -16, dy: 1 },
            InputEvent::MouseWheelPixel { dx: -16, dy: 1 },
        ],
        t1,
    );
    let horiz = drain_host_input_events();
    assert_eq!(horiz.len(), 1);
    assert!(matches!(
        horiz[0],
        HostInputCommand::MouseWheel {
            delta: -1,
            horizontal: true
        }
    ));

    // 单条双轴强弱悬殊事件（dx=-48, dy=5）仅按主轴输出 1 条横向命令，不再拆成纵+横两条互相取消。
    reset_host_queues();
    inject_input_events_at(&[InputEvent::MouseWheelPixel { dx: -48, dy: 5 }], t1);
    let single = drain_host_input_events();
    assert_eq!(single.len(), 1);
    assert!(matches!(
        single[0],
        HostInputCommand::MouseWheel {
            delta: -2,
            horizontal: true
        }
    ));
}

#[test]
fn host_input_injector_aligns_horizontal_wheel_signs_for_pixel_and_discrete() {
    let _guard = host_queue_test_lock();
    reset_host_queues();
    let t0 = Instant::now();

    // 0. 视口向上/向下滚（纵向双方一致，不取反）
    inject_input_events_at(&[InputEvent::MouseWheelPixel { dx: 0, dy: 48 }], t0);
    let px_up = drain_host_input_events();
    inject_input_events_at(
        &[InputEvent::MouseWheel {
            delta: 2,
            horizontal: false,
        }],
        t0,
    );
    let line_up = drain_host_input_events();
    assert!(matches!(
        px_up.as_slice(),
        [HostInputCommand::MouseWheel {
            delta: 2,
            horizontal: false
        }]
    ));
    assert!(matches!(
        line_up.as_slice(),
        [HostInputCommand::MouseWheel {
            delta: 2,
            horizontal: false
        }]
    ));

    // 1. 视口向右滚（DOM deltaX > 0）：
    //    - MouseWheelPixel: dx = -48 -> Android 手指左滑 (delta = -2, horizontal = true)
    //    - 离散 MouseWheel: delta = +2, horizontal = true -> Android 手指左滑 (delta = -2, horizontal = true)
    inject_input_events_at(&[InputEvent::MouseWheelPixel { dx: -48, dy: 0 }], t0);
    let px_right = drain_host_input_events();
    inject_input_events_at(
        &[InputEvent::MouseWheel {
            delta: 2,
            horizontal: true,
        }],
        t0,
    );
    let line_right = drain_host_input_events();
    assert!(matches!(
        px_right.as_slice(),
        [HostInputCommand::MouseWheel {
            delta: -2,
            horizontal: true
        }]
    ));
    assert!(matches!(
        line_right.as_slice(),
        [HostInputCommand::MouseWheel {
            delta: -2,
            horizontal: true
        }]
    ));

    // 2. 视口向左滚（DOM deltaX < 0）：
    //    - MouseWheelPixel: dx = +48 -> Android 手指右滑 (delta = +2, horizontal = true)
    //    - 离散 MouseWheel: delta = -2, horizontal = true -> Android 手指右滑 (delta = +2, horizontal = true)
    inject_input_events_at(&[InputEvent::MouseWheelPixel { dx: 48, dy: 0 }], t0);
    let px_left = drain_host_input_events();
    inject_input_events_at(
        &[InputEvent::MouseWheel {
            delta: -2,
            horizontal: true,
        }],
        t0,
    );
    let line_left = drain_host_input_events();
    assert!(matches!(
        px_left.as_slice(),
        [HostInputCommand::MouseWheel {
            delta: 2,
            horizontal: true
        }]
    ));
    assert!(matches!(
        line_left.as_slice(),
        [HostInputCommand::MouseWheel {
            delta: 2,
            horizontal: true
        }]
    ));

    // 3. 极端值 i16::MIN / i16::MAX 绝不 panic（安全饱和）
    inject_input_events_at(
        &[
            InputEvent::MouseWheelPixel {
                dx: i16::MIN,
                dy: i16::MIN,
            },
            InputEvent::MouseWheel {
                delta: i16::MIN,
                horizontal: true,
            },
        ],
        t0,
    );
    let extreme = drain_host_input_events();
    assert_eq!(extreme.len(), 2);
    assert!(matches!(
        extreme[0],
        HostInputCommand::MouseWheel {
            delta: -1365,
            horizontal: false
        }
    ));
    assert!(matches!(
        extreme[1],
        HostInputCommand::MouseWheel {
            delta: i16::MAX,
            horizontal: true
        }
    ));
}

#[test]
fn host_input_injector_coalesces_adjacent_same_axis_wheel_and_cancels_zero_sum() {
    let _guard = host_queue_test_lock();
    reset_host_queues();
    let t0 = Instant::now();

    // 同轴相邻合并 + 跨轴保持独立 + 正反等量抵消自动弹出（不留 delta=0 死命令）
    inject_input_events_at(
        &[
            InputEvent::MouseWheel {
                delta: -2,
                horizontal: false,
            },
            InputEvent::MouseWheel {
                delta: -3,
                horizontal: false,
            },
            InputEvent::MouseWheel {
                delta: 1,
                horizontal: true,
            },
            InputEvent::MouseWheel {
                delta: -1,
                horizontal: true,
            },
            InputEvent::MouseWheel {
                delta: i16::MAX,
                horizontal: false,
            },
        ],
        t0,
    );

    // 横向 +1 与 -1 抵消弹出后，后续纵向 i16::MAX 会与前一条纵向 -5 合并为 i16::MAX - 5。
    let drained = drain_host_input_events();
    assert_eq!(drained.len(), 1);
    assert!(matches!(
        drained[0],
        HostInputCommand::MouseWheel {
            delta,
            horizontal: false
        } if delta == i16::MAX - 5
    ));

    // 饱和加法防溢出
    inject_input_events_at(
        &[
            InputEvent::MouseWheel {
                delta: i16::MAX,
                horizontal: false,
            },
            InputEvent::MouseWheel {
                delta: 10,
                horizontal: false,
            },
        ],
        t0,
    );
    let sat = drain_host_input_events();
    assert!(matches!(
        sat.as_slice(),
        [HostInputCommand::MouseWheel {
            delta: i16::MAX,
            horizontal: false
        }]
    ));
}

fn real_h264_idr(tag: u8) -> Vec<u8> {
    vec![
        0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0, 0, 0, 1, 0x65, 0x88,
        tag,
    ]
}

fn real_hevc_idr(tag: u8, with_vps: bool) -> Vec<u8> {
    let mut out = Vec::new();
    if with_vps {
        out.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0C]);
    }
    out.extend_from_slice(&[
        0, 0, 0, 1, 0x42, 0x01, 0x01, 0, 0, 0, 1, 0x44, 0x01, 0xC1, 0, 0, 0, 1, 0x26, 0x01, tag,
    ]);
    out
}

#[test]
fn push_host_encoded_frame_with_timestamp_applies_safe_pts_delta_and_stays_monotonic() {
    let _guard = host_queue_test_lock();
    reset_host_queues();
    let t0 = Instant::now();
    let cfg = PipelineConfig {
        resolution: Resolution::new(1080, 1920),
        fps: 60,
        bitrate_bps: 8_000_000,
        clock_origin_us: Some(1_000_000),
        ..PipelineConfig::default()
    };
    let mut cap = AndroidCaptureBackend::new_at(&cfg, t0);
    let _ = drain_host_encoder_commands_at(t0);

    // 正常负偏移 -12,000us -> timestamp_us = 1_100_000 - 12_000 = 1_088_000 -> rel = 88_000
    push_host_encoded_frame_with_timestamp_at(sample_packet(1, true), true, -12_000, 1_100_000, t0);
    let f1 = cap
        .next_frame_at(Duration::from_millis(5), t0)
        .expect("f1 ok")
        .expect("f1 present");
    assert_eq!(f1.timestamp, Timestamp(88_000));

    // 正偏移 (+500) 归零 -> rel = 110_000
    push_host_encoded_frame_with_timestamp_at(sample_packet(2, false), false, 500, 1_110_000, t0);
    let f2 = cap
        .next_frame_at(Duration::from_millis(5), t0)
        .expect("f2 ok")
        .expect("f2 present");
    assert_eq!(f2.timestamp, Timestamp(110_000));

    // 超出 MAX_PTS_LAG_US (-2_000_000) 与 i64::MIN 安全归零且零溢出
    push_host_encoded_frame_with_timestamp_at(
        sample_packet(3, false),
        false,
        -2_000_000,
        1_120_000,
        t0,
    );
    push_host_encoded_frame_with_timestamp_at(
        sample_packet(4, false),
        false,
        i64::MIN,
        1_130_000,
        t0,
    );
    let f3 = cap
        .next_frame_at(Duration::from_millis(5), t0)
        .expect("f3 ok")
        .expect("f3 present");
    let f4 = cap
        .next_frame_at(Duration::from_millis(5), t0)
        .expect("f4 ok")
        .expect("f4 present");
    assert_eq!(f3.timestamp, Timestamp(120_000));
    assert_eq!(f4.timestamp, Timestamp(130_000));

    // 偏移抖动导致原始时间戳倒退时，`next_frame` 仍保证严格单调递增 (+1us)
    push_host_encoded_frame_with_timestamp_at(
        sample_packet(5, false),
        false,
        -50_000,
        1_135_000,
        t0,
    );
    let f5 = cap
        .next_frame_at(Duration::from_millis(5), t0)
        .expect("f5 ok")
        .expect("f5 present");
    assert_eq!(f5.timestamp, Timestamp(130_001));
}

#[test]
fn start_hevc_folds_preceding_stop_while_start_h264_preserves_stop() {
    let _guard = host_queue_test_lock();
    reset_host_queues();
    let t0 = Instant::now();

    // 模拟从 H.264 切换到 HEVC：旧 Stop 仍在队列中，新 Start(hevc) 必须折叠掉前置 Stop 防 900ms 抢锁
    push_encoder_command_at(HostEncoderCommand::Stop, t0);
    let hevc_cfg = PipelineConfig {
        codec: Codec::Hevc,
        resolution: Resolution::new(1080, 1920),
        fps: 60,
        bitrate_bps: 8_000_000,
        ..PipelineConfig::default()
    };
    let _hevc_cap = AndroidCaptureBackend::new_at(&hevc_cfg, t0);
    let cmds = drain_host_encoder_commands_at(t0);
    assert_eq!(cmds.len(), 1);
    assert!(matches!(
        cmds[0],
        HostEncoderCommand::Start { codec: "hevc", .. }
    ));

    // 模拟从 HEVC 回退 H.264：必须保留前置 Stop，确保 Kotlin 强制重建编码器并重绑 Surface 吐出首帧 IDR
    push_encoder_command_at(HostEncoderCommand::Stop, t0);
    let h264_cfg = PipelineConfig {
        codec: Codec::H264,
        resolution: Resolution::new(1080, 1920),
        fps: 60,
        bitrate_bps: 8_000_000,
        ..PipelineConfig::default()
    };
    let _h264_cap = AndroidCaptureBackend::new_at(&h264_cfg, t0);
    let fb_cmds = drain_host_encoder_commands_at(t0);
    assert_eq!(fb_cmds.len(), 2);
    assert!(matches!(fb_cmds[0], HostEncoderCommand::Stop));
    assert!(matches!(
        fb_cmds[1],
        HostEncoderCommand::Start { codec: "h264", .. }
    ));
}

#[test]
fn hevc_codec_mismatch_ignores_pre_drain_bleed_and_recovers_via_non_fatal_timeout() {
    let _guard = host_queue_test_lock();
    reset_host_queues();
    let t0 = Instant::now();
    let hevc_cfg = PipelineConfig {
        codec: Codec::Hevc,
        resolution: Resolution::new(1080, 1920),
        fps: 60,
        bitrate_bps: 8_000_000,
        ..PipelineConfig::default()
    };
    let mut cap = AndroidCaptureBackend::new_at(&hevc_cfg, t0);
    let mut enc = AndroidPassthroughEncoder::new(Codec::Hevc);

    // 1. Kotlin 尚未 drain Start(hevc) 前，旧编码器吐出 H.264 IDR：
    //    必须丢弃防污染队列，且绝不置位 saw_mismatched_keyframe。
    push_host_encoded_frame_with_timestamp_at(real_h264_idr(1), true, 0, 1_000, t0);
    assert!(cap
        .next_frame_at(Duration::from_millis(1), t0 + Duration::from_secs(5))
        .expect("ok")
        .is_none());

    // 2. Kotlin drain Start(hevc) 后若慢启动（未收到任何 H.264 错配帧）：超 1.4s 也不得误触发哨兵。
    let t_drain = t0 + Duration::from_millis(5);
    let _ = drain_host_encoder_commands_at(t_drain);
    assert!(cap
        .next_frame_at(
            Duration::from_millis(1),
            t_drain + CODEC_MISMATCH_GRACE + Duration::from_secs(1),
        )
        .expect("ok")
        .is_none());

    // 3. Kotlin 静默回退到 H.264 并在 drain 之后送入 H.264 IDR：
    //    宽限期内仍等待（不误杀），满 CODEC_MISMATCH_GRACE 后产出哨兵帧且不推进 last_rel_us，
    //    encode 返回非致命 Error::Timeout 驱动 host_bridge 熔断切回 H.264。
    push_host_encoded_frame_with_timestamp_at(
        real_h264_idr(2),
        true,
        0,
        2_000,
        t_drain + Duration::from_millis(50),
    );
    assert!(cap
        .next_frame_at(
            Duration::from_millis(1),
            t_drain + CODEC_MISMATCH_GRACE - Duration::from_millis(1),
        )
        .expect("ok")
        .is_none());

    let sentinel = cap
        .next_frame_at(Duration::from_millis(1), t_drain + CODEC_MISMATCH_GRACE)
        .expect("ok")
        .expect("mismatch sentinel present");
    assert_eq!(cap.last_rel_us, 0, "哨兵帧不得推进 last_rel_us");
    let err = enc
        .encode(&sentinel, false, Timestamp(u32::MAX))
        .expect_err("sentinel must return non-fatal timeout");
    assert!(matches!(err, rc_types::Error::Timeout(_)));
    assert!(!err.is_fatal(), "必须非致命，避免杀死整条管线");

    // 4. 若在宽限前/后收到真实 HEVC IDR（即使省略 VPS），立即消警并正常放行。
    let hevc_payload = real_hevc_idr(9, false);
    push_host_encoded_frame_with_timestamp_at(
        hevc_payload.clone(),
        true,
        0,
        3_000,
        t_drain + Duration::from_millis(100),
    );
    let real_frame = cap
        .next_frame_at(Duration::from_millis(1), t_drain + Duration::from_secs(5))
        .expect("ok")
        .expect("real hevc frame");
    let encoded = enc
        .encode(&real_frame, false, Timestamp(u32::MAX))
        .expect("real hevc frame encodes cleanly");
    assert!(encoded.is_keyframe);
    assert_eq!(encoded.data, hevc_payload);
}

#[test]
fn h264_pipeline_rejects_stale_hevc_idr_without_vps_and_reset_clears_codec_state() {
    let _guard = host_queue_test_lock();
    reset_host_queues();
    let t0 = Instant::now();
    let h264_cfg = PipelineConfig {
        codec: Codec::H264,
        resolution: Resolution::new(1080, 1920),
        fps: 60,
        bitrate_bps: 8_000_000,
        ..PipelineConfig::default()
    };
    let mut cap = AndroidCaptureBackend::new_at(&h264_cfg, t0);
    let _ = drain_host_encoder_commands_at(t0);

    // 残留的无 VPS HEVC IDR 及其后续 P 帧必须被拦截，不得混入 H.264 管线
    push_host_encoded_frame_with_timestamp_at(real_hevc_idr(1, false), true, 0, 1_000, t0);
    push_host_encoded_frame_with_timestamp_at(sample_packet(2, false), false, 0, 2_000, t0);
    assert!(cap
        .next_frame_at(Duration::from_millis(1), t0 + Duration::from_secs(5))
        .expect("ok")
        .is_none());

    // 真正 H.264 IDR 到达后立刻恢复出帧
    let h264_payload = real_h264_idr(3);
    push_host_encoded_frame_with_timestamp_at(h264_payload.clone(), true, 0, 3_000, t0);
    let frame = cap
        .next_frame_at(Duration::from_millis(1), t0)
        .expect("ok")
        .expect("h264 frame present");
    let mut enc = AndroidPassthroughEncoder::new(Codec::H264);
    assert_eq!(
        enc.encode(&frame, false, Timestamp(u32::MAX))
            .expect("ok")
            .data,
        h264_payload
    );

    // reset_host_queues 必须复位所有新增编解码状态字段
    reset_host_queues();
    {
        let fq = frame_queue().0.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(fq.expected_codec, Codec::H264);
        assert_eq!(fq.start_epoch, 0);
        assert!(fq.start_drained_at.is_none());
        assert!(!fq.saw_mismatched_keyframe);
        assert!(!fq.saw_matched_keyframe);
    }
    {
        let cmds = encoder_cmds().lock().unwrap_or_else(|e| e.into_inner());
        assert!(cmds.pending_start_epoch.is_none());
    }
}

#[cfg(not(target_os = "android"))]
#[test]
fn native_surface_capture_handshake_prevents_aba_and_routes_idr_without_cmd_queue() {
    use crate::host_encoder::surface::{
        allocate_surface_generation, publish_native_surface, AcquiredWindow, NdkEncoderControl,
    };

    let _guard = host_queue_test_lock();
    reset_host_queues();
    let t0 = Instant::now();

    let g1 = allocate_surface_generation();
    let ctrl1 = Arc::new(NdkEncoderControl::new());
    publish_native_surface(
        g1,
        AcquiredWindow::from_test_token(11).unwrap(),
        1080,
        2400,
        Codec::Hevc,
        Arc::clone(&ctrl1),
    );

    let cfg = PipelineConfig {
        codec: Codec::Hevc,
        resolution: Resolution::new(1080, 2400),
        fps: 60,
        bitrate_bps: 8_000_000,
        ..PipelineConfig::default()
    };
    let mut cap = AndroidCaptureBackend::new_at(&cfg, t0);
    let cmds = drain_host_encoder_commands_at(t0);
    assert_eq!(cmds.len(), 1);
    assert!(matches!(
        cmds[0],
        HostEncoderCommand::AttachSurface {
            width: 1080,
            height: 2400,
            surface_generation,
            codec: "hevc",
        } if surface_generation == g1
    ));
    let wire = serde_json::to_value(&cmds[0]).expect("serialize AttachSurface");
    assert_eq!(wire["kind"], "attach_surface");
    assert_eq!(wire["surface_generation"], g1);
    assert_eq!(wire["codec"], "hevc");

    // Legacy Kotlin JNI frames must be dropped while native surface owns FRAME_QUEUE.
    push_host_encoded_frame_with_timestamp_at(real_hevc_idr(1, true), true, 0, 1_000, t0);
    assert!(cap
        .next_frame_at(Duration::from_millis(1), t0)
        .expect("ok")
        .is_none());

    // Wrong generation native frames must be rejected (ABA isolation).
    assert!(!push_native_host_encoded_frame_at(
        g1 + 99,
        real_hevc_idr(2, true),
        true,
        0,
        1_500,
    ));
    assert!(cap
        .next_frame_at(Duration::from_millis(1), t0)
        .expect("ok")
        .is_none());

    // Matching generation IDR is accepted and does NOT touch ENCODER_CMDS.
    let idr = real_hevc_idr(3, true);
    assert!(!push_native_host_encoded_frame_at(
        g1,
        idr.clone(),
        true,
        -5_000,
        20_000
    ));
    assert!(drain_host_encoder_commands_at(t0).is_empty());
    let frame = cap
        .next_frame_at(Duration::from_millis(1), t0)
        .expect("ok")
        .expect("native IDR present");
    let pkt = frame
        .resource_guard
        .as_ref()
        .and_then(|g| g.downcast_ref::<AndroidEncodedPacket>())
        .expect("packet attached");
    assert_eq!(pkt.data, idr);

    // Overflow in native mode returns true (overflow_needs_idr) without pushing to ENCODER_CMDS.
    for i in 0..MAX_FRAME_QUEUE as u8 {
        assert!(!push_native_host_encoded_frame_at(
            g1,
            sample_packet(i, false),
            false,
            0,
            25_000 + u64::from(i) * 1_000,
        ));
    }
    assert!(
        push_native_host_encoded_frame_at(g1, sample_packet(99, false), false, 0, 50_000),
        "overflow must return true so NDK worker triggers local IDR throttle"
    );
    assert!(
        drain_host_encoder_commands_at(t0 + Duration::from_secs(1)).is_empty(),
        "native overflow must never pollute ENCODER_CMDS"
    );

    // CaptureBackend::rebuild() signals NdkEncoderControl directly without ENCODER_CMDS.
    cap.rebuild().expect("rebuild ok");
    assert!(ctrl1.take_pending_idr());
    assert!(drain_host_encoder_commands_at(t0).is_empty());

    // Fatal encoder signal produces NativeEncoderFailedSentinel after normal timeout wait.
    signal_native_encoder_failed(g1 + 50); // stale gen ignored
    assert!(cap
        .next_frame_at(Duration::from_millis(1), t0)
        .expect("ok")
        .is_none());
    signal_native_encoder_failed(g1);
    let sentinel = cap
        .next_frame_at(Duration::from_millis(1), t0)
        .expect("ok")
        .expect("NativeEncoderFailedSentinel present");
    assert!(sentinel
        .resource_guard
        .as_ref()
        .is_some_and(|g| g.is::<NativeEncoderFailedSentinel>()));

    // Dropping capture emits DetachSurface(g1) once.
    drop(cap);
    let detach_cmds = drain_host_encoder_commands_at(t0);
    assert_eq!(detach_cmds.len(), 1);
    assert!(matches!(
        detach_cmds[0],
        HostEncoderCommand::DetachSurface { surface_generation } if surface_generation == g1
    ));
}

#[test]
fn attach_and_detach_surface_command_folding_prevents_stale_cycles() {
    let _guard = host_queue_test_lock();
    reset_host_queues();
    let t0 = Instant::now();

    // Unconsumed AttachSurface(1) + DetachSurface(1) -> removes AttachSurface(1), keeps DetachSurface(1).
    push_encoder_command_at(
        HostEncoderCommand::AttachSurface {
            width: 1080,
            height: 2400,
            surface_generation: 1,
            codec: "hevc",
        },
        t0,
    );
    push_encoder_command_at(
        HostEncoderCommand::DetachSurface {
            surface_generation: 1,
        },
        t0,
    );
    // Duplicate DetachSurface(1) deduplicated.
    push_encoder_command_at(
        HostEncoderCommand::DetachSurface {
            surface_generation: 1,
        },
        t0,
    );
    let cmds = drain_host_encoder_commands_at(t0);
    assert_eq!(cmds.len(), 1);
    assert!(matches!(
        cmds[0],
        HostEncoderCommand::DetachSurface {
            surface_generation: 1
        }
    ));

    // Newer AttachSurface(2) folds unconsumed DetachSurface(1) and rejects late DetachSurface(1).
    push_encoder_command_at(
        HostEncoderCommand::DetachSurface {
            surface_generation: 1,
        },
        t0,
    );
    push_encoder_command_at(
        HostEncoderCommand::AttachSurface {
            width: 720,
            height: 1280,
            surface_generation: 2,
            codec: "h264",
        },
        t0,
    );
    push_encoder_command_at(
        HostEncoderCommand::DetachSurface {
            surface_generation: 1,
        },
        t0,
    );
    let cmds2 = drain_host_encoder_commands_at(t0);
    assert_eq!(cmds2.len(), 1);
    assert!(matches!(
        cmds2[0],
        HostEncoderCommand::AttachSurface {
            width: 720,
            height: 1280,
            surface_generation: 2,
            codec: "h264",
        }
    ));

    // Rapid churn: Detach(1) -> Attach(2) -> Detach(2) yields monotonic watermark DetachSurface(2),
    // and any stale AttachSurface(1) arriving afterwards is rejected.
    push_encoder_command_at(
        HostEncoderCommand::DetachSurface {
            surface_generation: 1,
        },
        t0,
    );
    push_encoder_command_at(
        HostEncoderCommand::AttachSurface {
            width: 1080,
            height: 2400,
            surface_generation: 2,
            codec: "hevc",
        },
        t0,
    );
    push_encoder_command_at(
        HostEncoderCommand::DetachSurface {
            surface_generation: 2,
        },
        t0,
    );
    push_encoder_command_at(
        HostEncoderCommand::AttachSurface {
            width: 1080,
            height: 2400,
            surface_generation: 1,
            codec: "hevc",
        },
        t0,
    );
    let cmds3 = drain_host_encoder_commands_at(t0);
    assert_eq!(cmds3.len(), 1);
    assert!(matches!(
        cmds3[0],
        HostEncoderCommand::DetachSurface {
            surface_generation: 2
        }
    ));

    // Monotonic watermark collapsing: Detach(1) + Detach(3) + stale Detach(2) -> single Detach(3).
    push_encoder_command_at(
        HostEncoderCommand::DetachSurface {
            surface_generation: 1,
        },
        t0,
    );
    push_encoder_command_at(
        HostEncoderCommand::DetachSurface {
            surface_generation: 3,
        },
        t0,
    );
    push_encoder_command_at(
        HostEncoderCommand::DetachSurface {
            surface_generation: 2,
        },
        t0,
    );
    let cmds4 = drain_host_encoder_commands_at(t0);
    assert_eq!(cmds4.len(), 1);
    assert!(matches!(
        cmds4[0],
        HostEncoderCommand::DetachSurface {
            surface_generation: 3
        }
    ));
}

#[cfg(not(target_os = "android"))]
#[test]
fn native_encoder_early_failure_before_capture_creation_is_never_lost() {
    use crate::host_encoder::surface::{
        allocate_surface_generation, host_encoder_diagnostics_snapshot, publish_native_surface,
        record_host_encoder_started, AcquiredWindow, NdkEncoderControl,
    };

    let _guard = host_queue_test_lock();
    reset_host_queues();
    let t0 = Instant::now();

    let g = allocate_surface_generation();
    let ctrl = Arc::new(NdkEncoderControl::new());
    publish_native_surface(
        g,
        AcquiredWindow::from_test_token(77).unwrap(),
        1080,
        2400,
        Codec::Hevc,
        Arc::clone(&ctrl),
    );
    record_host_encoder_started(
        "ndk_surface",
        "hevc",
        "c2.qti.hevc.encoder",
        "vbr-full",
        1080,
        2400,
        60,
        g,
        8_000_000,
    );

    // Simulate worker failing BEFORE AndroidCaptureBackend::new_at binds FRAME_QUEUE.native_generation:
    ctrl.mark_failed();
    signal_native_encoder_failed(g);

    let cfg = PipelineConfig {
        codec: Codec::Hevc,
        resolution: Resolution::new(1080, 2400),
        fps: 60,
        bitrate_bps: 8_000_000,
        ..PipelineConfig::default()
    };
    let mut cap = AndroidCaptureBackend::new_at(&cfg, t0);
    let sentinel = cap
        .next_frame_at(Duration::from_millis(1), t0)
        .expect("ok")
        .expect("early failure must surface NativeEncoderFailedSentinel");
    assert!(sentinel
        .resource_guard
        .as_ref()
        .is_some_and(|g| g.is::<NativeEncoderFailedSentinel>()));

    drop(cap);
    reset_host_queues();
    assert_eq!(host_encoder_diagnostics_snapshot().mode, "idle");
}

#[test]
fn active_hevc_session_midstream_oem_h264_downgrade_probes_and_recovers() {
    let _guard = host_queue_test_lock();
    reset_host_queues();
    let t0 = Instant::now();
    let hevc_cfg = PipelineConfig {
        codec: Codec::Hevc,
        resolution: Resolution::new(1080, 2400),
        fps: 60,
        bitrate_bps: 8_000_000,
        ..PipelineConfig::default()
    };
    let mut cap = AndroidCaptureBackend::new_at(&hevc_cfg, t0);
    let _ = drain_host_encoder_commands_at(t0);

    // 1. Healthy HEVC session already established (`saw_matched_keyframe = true`).
    let hevc_idr = real_hevc_idr(1, true);
    push_host_encoded_frame_with_timestamp_at(
        hevc_idr.clone(),
        true,
        0,
        1_000,
        t0 + Duration::from_millis(50),
    );
    let first = cap
        .next_frame_at(Duration::from_millis(1), t0 + Duration::from_millis(50))
        .expect("ok")
        .expect("first HEVC IDR");
    let mut enc = AndroidPassthroughEncoder::new(Codec::Hevc);
    assert_eq!(
        enc.encode(&first, false, Timestamp(u32::MAX))
            .expect("ok")
            .data,
        hevc_idr
    );

    // 2. Active session suddenly receives an H.264 IDR (OEM MediaCodec ERROR_RECLAIMED fallback):
    //    must emit 1 throttled RequestIdr probe, NOT immediately trip before grace window.
    let t_downgrade = t0 + Duration::from_secs(5);
    push_host_encoded_frame_with_timestamp_at(real_h264_idr(2), true, 0, 5_000_000, t_downgrade);
    let probe_cmds = drain_host_encoder_commands_at(t_downgrade);
    assert_eq!(probe_cmds.len(), 1);
    assert!(matches!(probe_cmds[0], HostEncoderCommand::RequestIdr));

    // A second H.264 IDR during grace window does NOT emit another RequestIdr storm.
    push_host_encoded_frame_with_timestamp_at(
        real_h264_idr(3),
        true,
        0,
        5_500_000,
        t_downgrade + Duration::from_millis(500),
    );
    assert!(
        drain_host_encoder_commands_at(t_downgrade + Duration::from_millis(500)).is_empty(),
        "must not spam RequestIdr during mid-session mismatch grace"
    );
    assert!(cap
        .next_frame_at(
            Duration::from_millis(1),
            t_downgrade + CODEC_MISMATCH_GRACE - Duration::from_millis(10)
        )
        .expect("ok")
        .is_none());

    // 3. After CODEC_MISMATCH_GRACE with no matching HEVC IDR -> emits CodecMismatchSentinel.
    let sentinel = cap
        .next_frame_at(Duration::from_millis(1), t_downgrade + CODEC_MISMATCH_GRACE)
        .expect("ok")
        .expect("mid-session mismatch sentinel present");
    let err = enc
        .encode(&sentinel, false, Timestamp(u32::MAX))
        .expect_err("must return non-fatal timeout for fallback");
    assert!(matches!(err, rc_types::Error::Timeout(_)));
    assert!(!err.is_fatal());

    // 4. If a healthy HEVC IDR arrives before grace expires, mismatch timer resets cleanly.
    let t_recover = t_downgrade + Duration::from_secs(10);
    push_host_encoded_frame_with_timestamp_at(
        real_hevc_idr(4, true),
        true,
        0,
        15_000_000,
        t_recover,
    );
    assert!(cap
        .next_frame_at(Duration::from_millis(1), t_recover)
        .expect("ok")
        .is_some());
    assert!(cap
        .next_frame_at(Duration::from_millis(1), t_recover + Duration::from_secs(5))
        .expect("ok")
        .is_none());
}
