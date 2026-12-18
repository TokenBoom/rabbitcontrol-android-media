use std::time::{Duration, Instant};

use rc_encode::Codec;
use rc_pipeline::PipelineConfig;
use rc_types::Timestamp;

use super::{
    host_queue_test_lock, push_host_encoded_frame_with_timestamp_at, reset_host_queues,
    AndroidCaptureBackend,
};

#[test]
fn android_capture_wraps_timestamp_across_u32_max() {
    let _g = host_queue_test_lock();
    reset_host_queues();
    let origin_us: u64 = 1_000_000;
    let cfg = PipelineConfig {
        clock_origin_us: Some(origin_us),
        codec: Codec::H264,
        ..PipelineConfig::default()
    };
    let mut cap = AndroidCaptureBackend::new(&cfg);
    let now = Instant::now();

    let pre_wrap_clock = origin_us + u64::from(u32::MAX) - 5_000;
    push_host_encoded_frame_with_timestamp_at(vec![0, 0, 0, 1, 0x65], true, 0, pre_wrap_clock, now);
    let f1 = cap
        .next_frame_at(Duration::from_millis(1), now)
        .expect("ok")
        .expect("pre-wrap frame");
    assert_eq!(f1.timestamp, Timestamp(u32::MAX - 5_000));

    let post_wrap_clock = origin_us + (1u64 << 32) + 12_345;
    push_host_encoded_frame_with_timestamp_at(
        vec![0, 0, 0, 1, 0x41],
        false,
        0,
        post_wrap_clock,
        now + Duration::from_millis(16),
    );
    let f2 = cap
        .next_frame_at(Duration::from_millis(1), now + Duration::from_millis(16))
        .expect("ok")
        .expect("post-wrap frame");
    assert_eq!(
        f2.timestamp,
        Timestamp(12_345),
        "Android 被控端采集跨 u32::MAX 必须模回绕而非饱和锁死"
    );
}
