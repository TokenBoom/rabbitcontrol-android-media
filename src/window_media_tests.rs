use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rc_encode::Codec;
use rc_session::WindowEncodedFrame;
use rc_types::{FrameSeq, Timestamp};

use super::{
    Registry, StreamResources, WindowDecodeOutcome, WindowStreamDecoder, STREAM_QUEUE_DEPTH,
};

fn frame(stream_id: u8, seq: u64, is_idr: bool) -> WindowEncodedFrame {
    WindowEncodedFrame {
        stream_id,
        frame_seq: FrameSeq(seq),
        is_idr,
        codec: Codec::H264,
        capture_ts: Timestamp::default(),
        encode_done_ts: Timestamp::default(),
        data: vec![0, 0, 0, 1],
    }
}

struct Scripted {
    outcome: WindowDecodeOutcome,
    gate: Arc<Mutex<()>>,
    seen: Arc<AtomicUsize>,
}

impl WindowStreamDecoder for Scripted {
    fn decode(&mut self, _frame: &WindowEncodedFrame) -> WindowDecodeOutcome {
        let _g = self.gate.lock().unwrap();
        self.seen.fetch_add(1, Ordering::SeqCst);
        self.outcome
    }
}

fn registry_with(
    outcome: WindowDecodeOutcome,
    gate: Arc<Mutex<()>>,
    seen: Arc<AtomicUsize>,
) -> Registry {
    Registry::new(Arc::new(move |_id: u8, _res: &StreamResources| {
        Box::new(Scripted {
            outcome,
            gate: Arc::clone(&gate),
            seen: Arc::clone(&seen),
        }) as Box<dyn WindowStreamDecoder>
    }))
}

fn wait_for(mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !cond() {
        assert!(Instant::now() < deadline, "condition not met in time");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn decoded_idr_is_acknowledged_per_stream() {
    let seen = Arc::new(AtomicUsize::new(0));
    let mut reg = registry_with(
        WindowDecodeOutcome::Decoded,
        Arc::default(),
        Arc::clone(&seen),
    );
    reg.deliver(frame(3, 10, true));
    reg.deliver(frame(3, 11, false));
    reg.deliver(frame(0, 12, true));
    wait_for(|| seen.load(Ordering::SeqCst) == 2);
    let (requests, decoded) = reg.drain();
    assert!(requests.is_empty());
    assert_eq!(decoded, vec![(3, 10)]);
    assert!(reg.drain().1.is_empty());
    reg.reset();
}

#[test]
fn need_keyframe_requests_idr_once() {
    let seen = Arc::new(AtomicUsize::new(0));
    let mut reg = registry_with(
        WindowDecodeOutcome::NeedKeyframe,
        Arc::default(),
        Arc::clone(&seen),
    );
    reg.deliver(frame(5, 1, false));
    reg.deliver(frame(5, 2, false));
    wait_for(|| seen.load(Ordering::SeqCst) == 2);
    assert_eq!(reg.drain(), (vec![5], vec![]));
    reg.reset();
}

#[test]
fn full_queue_drops_and_requests_idr_without_blocking() {
    let gate = Arc::new(Mutex::new(()));
    let seen = Arc::new(AtomicUsize::new(0));
    let mut reg = registry_with(
        WindowDecodeOutcome::Decoded,
        Arc::clone(&gate),
        Arc::clone(&seen),
    );
    let held = gate.lock().unwrap();
    // One frame parks inside the blocked worker, the queue then fills, the rest overflow.
    for seq in 0..(STREAM_QUEUE_DEPTH as u64 + 4) {
        reg.deliver(frame(7, seq, false));
    }
    let (requests, _) = reg.drain();
    assert_eq!(requests, vec![7]);
    drop(held);
    reg.reset();
    assert!(seen.load(Ordering::SeqCst) <= STREAM_QUEUE_DEPTH + 1);
}

#[test]
fn release_and_reset_stop_workers_and_clear_signals() {
    let seen = Arc::new(AtomicUsize::new(0));
    let mut reg = registry_with(
        WindowDecodeOutcome::NeedKeyframe,
        Arc::default(),
        Arc::clone(&seen),
    );
    reg.deliver(frame(1, 1, false));
    reg.deliver(frame(2, 1, false));
    wait_for(|| seen.load(Ordering::SeqCst) == 2);
    reg.release(1);
    assert!(!reg.streams.contains_key(&1));
    reg.reset();
    assert!(reg.streams.is_empty());
    assert_eq!(reg.drain(), (vec![], vec![]));
}
