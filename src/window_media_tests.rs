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

mod review_pr10 {
    use super::*;
    use crate::window_media as wm;
    use std::sync::mpsc;

    /// Serializes the tests that touch the process-global registry under `cargo test`.
    static GLOBAL_REGISTRY: Mutex<()> = Mutex::new(());

    struct StepDecoder {
        started: mpsc::Sender<u64>,
        resume: mpsc::Receiver<()>,
    }
    impl WindowStreamDecoder for StepDecoder {
        fn decode(&mut self, frame: &WindowEncodedFrame) -> WindowDecodeOutcome {
            self.started.send(frame.frame_seq.0).unwrap();
            let _ = self.resume.recv();
            WindowDecodeOutcome::Decoded
        }
    }
    fn stepped() -> (Registry, mpsc::Receiver<u64>, mpsc::Sender<()>) {
        let (start, started) = mpsc::channel();
        let (resume, tick) = mpsc::channel();
        let dec = Mutex::new(Some(StepDecoder {
            started: start,
            resume: tick,
        }));
        let reg = Registry::new(Arc::new(move |_, _| {
            Box::new(dec.lock().unwrap().take().unwrap())
        }));
        (reg, started, resume)
    }

    #[test]
    fn third_waiting_frame_must_overflow() {
        assert_eq!(STREAM_QUEUE_DEPTH, 2, "core caps every frame queue at 2");
        let (mut reg, started, resume) = stepped();
        reg.deliver(frame(7, 1, true));
        assert_eq!(started.recv().unwrap(), 1);
        for seq in 2..=4 {
            reg.deliver(frame(7, seq, false));
        }
        let requests = reg.drain().0;
        drop(resume);
        reg.reset();
        let queued: Vec<_> = started.try_iter().collect();
        assert!(
            queued.len() <= 2 && requests == vec![7],
            "pending seqs {queued:?}, IDR requests {requests:?}"
        );
    }

    #[test]
    fn dropped_reference_must_stop_following_delta_until_idr() {
        let (mut reg, started, resume) = stepped();
        reg.deliver(frame(7, 1, true));
        assert_eq!(started.recv().unwrap(), 1);
        let dropped = 2 + STREAM_QUEUE_DEPTH as u64;
        for seq in 2..=dropped {
            reg.deliver(frame(7, seq, false));
        }
        assert_eq!(reg.pending.lock().unwrap().idr_requests, vec![7]);
        resume.send(()).unwrap();
        assert_eq!(started.recv().unwrap(), 2);
        reg.deliver(frame(7, dropped + 1, false));
        drop(resume);
        reg.reset();
        let decoded: Vec<_> = started.try_iter().collect();
        assert!(
            !decoded.contains(&(dropped + 1)),
            "discarded P{dropped}, still passed seqs {decoded:?} to decoder before any new IDR"
        );
    }

    #[test]
    fn new_idr_reopens_stream_after_overflow() {
        let (mut reg, started, resume) = stepped();
        reg.deliver(frame(7, 1, true));
        assert_eq!(started.recv().unwrap(), 1);
        for seq in 2..=(2 + STREAM_QUEUE_DEPTH as u64) {
            reg.deliver(frame(7, seq, false));
        }
        assert!(reg.streams[&7].awaiting_idr);
        resume.send(()).unwrap();
        assert_eq!(started.recv().unwrap(), 2);
        resume.send(()).unwrap();
        assert_eq!(started.recv().unwrap(), 3);
        reg.deliver(frame(7, 20, true));
        assert!(!reg.streams[&7].awaiting_idr);
        reg.deliver(frame(7, 21, false));
        resume.send(()).unwrap();
        assert_eq!(started.recv().unwrap(), 20);
        resume.send(()).unwrap();
        assert_eq!(started.recv().unwrap(), 21);
        drop(resume);
        reg.reset();
    }

    #[test]
    fn unbind_must_discard_outgoing_signals() {
        let mut reg = registry_with(WindowDecodeOutcome::Decoded, Arc::default(), Arc::default());
        wm::push_idr_request(&reg.pending, 3);
        reg.deliver(frame(3, 12, true));
        reg.release(3);
        assert_eq!(reg.drain(), (vec![], vec![]));
    }

    #[test]
    fn old_session_sink_must_be_inert_after_reset() {
        let _g = GLOBAL_REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        let old = wm::frame_sink();
        wm::reset();
        old(frame(3, 13, true));
        let resurrected = wm::with_registry(|r| r.streams.contains_key(&3));
        wm::reset();
        assert!(
            !resurrected,
            "late callback re-created worker 3 after session reset"
        );
    }

    #[test]
    fn teardown_must_keep_registry_available_to_other_streams() {
        let _g = GLOBAL_REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        struct SlowDrop(mpsc::Sender<()>, mpsc::Receiver<()>);
        impl WindowStreamDecoder for SlowDrop {
            fn decode(&mut self, _: &WindowEncodedFrame) -> WindowDecodeOutcome {
                WindowDecodeOutcome::Decoded
            }
        }
        impl Drop for SlowDrop {
            fn drop(&mut self) {
                self.0.send(()).unwrap();
                let _ = self.1.recv();
            }
        }
        let (start, started) = mpsc::channel();
        let (resume, tick) = mpsc::channel();
        let dec = Mutex::new(Some(SlowDrop(start, tick)));
        wm::with_registry(|r| {
            *r = Registry::new(Arc::new(move |_, _| {
                Box::new(dec.lock().unwrap().take().unwrap())
            }));
            r.entry(7);
        });
        let closing = std::thread::spawn(|| wm::with_registry(|r| r.release(7)));
        started.recv().unwrap();
        let available = wm::registry().try_lock().is_ok();
        resume.send(()).unwrap();
        closing.join().unwrap();
        wm::with_registry(|r| *r = Registry::new(Arc::new(wm::platform_decoder)));
        assert!(
            available,
            "registry locked for duration of decoder teardown"
        );
    }
}
