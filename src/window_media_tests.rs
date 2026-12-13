use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

/// Decoder that reports every frame it starts (stream, seq) on a channel and returns a fixed outcome.
struct Scripted {
    outcome: WindowDecodeOutcome,
    gate: Arc<Mutex<()>>,
    started: mpsc::Sender<(u8, u64)>,
}

impl WindowStreamDecoder for Scripted {
    fn decode(&mut self, frame: &WindowEncodedFrame) -> WindowDecodeOutcome {
        let _ = self.started.send((frame.stream_id, frame.frame_seq.0));
        let _g = self.gate.lock().unwrap();
        self.outcome
    }
}

fn registry_with(
    outcome: WindowDecodeOutcome,
    gate: Arc<Mutex<()>>,
) -> (Registry, mpsc::Receiver<(u8, u64)>) {
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let reg = Registry::new(Arc::new(move |_id: u8, _res: &StreamResources| {
        Box::new(Scripted {
            outcome,
            gate: Arc::clone(&gate),
            started: tx.lock().unwrap().clone(),
        }) as Box<dyn WindowStreamDecoder>
    }));
    (reg, rx)
}

/// Waits for the worker to start `want`; signals of every earlier frame on that stream are then
/// already published (they are written before the worker dequeues the next frame).
fn expect_started(rx: &mpsc::Receiver<(u8, u64)>, want: (u8, u64)) {
    let got = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("decoder did not start frame");
    assert_eq!(got, want);
}

#[test]
fn decoded_idr_is_acknowledged_per_stream() {
    let (mut reg, started) = registry_with(WindowDecodeOutcome::Decoded, Arc::default());
    reg.entry(3);
    reg.deliver(frame(3, 10, true));
    reg.deliver(frame(3, 11, false));
    reg.deliver(frame(0, 12, true));
    expect_started(&started, (3, 10));
    expect_started(&started, (3, 11));
    reg.deliver(frame(3, 13, false));
    expect_started(&started, (3, 13));
    let (requests, decoded) = reg.drain();
    assert!(requests.is_empty());
    assert_eq!(decoded, vec![(3, 10)]);
    assert!(reg.drain().1.is_empty());
    reg.reset();
}

#[test]
fn need_keyframe_requests_idr_once() {
    let (mut reg, started) = registry_with(WindowDecodeOutcome::NeedKeyframe, Arc::default());
    reg.entry(5);
    for seq in 1..=3 {
        reg.deliver(frame(5, seq, false));
        expect_started(&started, (5, seq));
    }
    assert_eq!(reg.drain(), (vec![5], vec![]));
    reg.reset();
}

#[test]
fn full_queue_drops_and_requests_idr_without_blocking() {
    let gate = Arc::new(Mutex::new(()));
    let (mut reg, started) = registry_with(WindowDecodeOutcome::Decoded, Arc::clone(&gate));
    reg.entry(7);
    let held = gate.lock().unwrap();
    reg.deliver(frame(7, 0, true));
    expect_started(&started, (7, 0));
    // The worker is parked on frame 0: two frames queue, the rest overflow without blocking.
    for seq in 1..(STREAM_QUEUE_DEPTH as u64 + 4) {
        reg.deliver(frame(7, seq, false));
    }
    let (requests, _) = reg.drain();
    assert_eq!(requests, vec![7]);
    drop(held);
    reg.reset();
}

#[test]
fn release_and_reset_stop_workers_and_clear_signals() {
    let (mut reg, started) = registry_with(WindowDecodeOutcome::NeedKeyframe, Arc::default());
    reg.entry(1);
    reg.entry(2);
    reg.deliver(frame(1, 1, false));
    reg.deliver(frame(2, 1, false));
    let mut seen = vec![
        started.recv_timeout(Duration::from_secs(5)).unwrap(),
        started.recv_timeout(Duration::from_secs(5)).unwrap(),
    ];
    seen.sort_unstable();
    assert_eq!(seen, vec![(1, 1), (2, 1)]);
    reg.release(1);
    assert!(!reg.streams.contains_key(&1));
    reg.reset();
    assert!(reg.streams.is_empty());
    assert_eq!(reg.drain(), (vec![], vec![]));
}

#[test]
fn frames_for_unbound_streams_create_nothing() {
    let (mut reg, _started) = registry_with(WindowDecodeOutcome::Decoded, Arc::default());
    reg.deliver(frame(4, 1, true));
    assert!(reg.streams.is_empty());
    assert_eq!(reg.drain(), (vec![], vec![]));
}

#[test]
fn rebind_spawns_one_worker_and_requests_idr_newer_than_seen() {
    let (mut reg, started) = registry_with(WindowDecodeOutcome::Decoded, Arc::default());
    reg.entry(6);
    reg.deliver(frame(6, 1, true));
    expect_started(&started, (6, 1));
    reg.release(6);
    reg.deliver(frame(6, 2, false));
    assert!(!reg.streams.contains_key(&6));
    reg.entry(6);
    reg.request_fresh_idr(6);
    reg.entry(6);
    assert_eq!(reg.streams.len(), 1);
    // An IDR older than what was already seen does not satisfy the rebind request; a newer one does.
    reg.deliver(frame(6, 2, true));
    expect_started(&started, (6, 2));
    reg.deliver(frame(6, 3, true));
    expect_started(&started, (6, 3));
    reg.deliver(frame(6, 4, false));
    expect_started(&started, (6, 4));
    let (requests, decoded) = reg.drain();
    assert!(
        requests.is_empty(),
        "rebind request should be satisfied by IDR 3: {requests:?}"
    );
    assert_eq!(decoded, vec![(6, 2), (6, 3)]);
    reg.reset();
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
        reg.entry(7);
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
        reg.entry(7);
        reg.deliver(frame(7, 1, true));
        assert_eq!(started.recv().unwrap(), 1);
        let dropped = 2 + STREAM_QUEUE_DEPTH as u64;
        for seq in 2..=dropped {
            reg.deliver(frame(7, seq, false));
        }
        assert_eq!(reg.pending.lock().unwrap().requested_streams(), vec![7]);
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
        reg.entry(7);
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
        let (mut reg, _started) = registry_with(WindowDecodeOutcome::Decoded, Arc::default());
        reg.entry(3);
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
        let resurrected =
            wm::with_registry(|r| r.streams.contains_key(&3) || r.last_seq.contains_key(&3));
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

    // Do not use reset() to synchronize. The reaper is asynchronous and may skip queued frames.
    fn fill_and_overflow() -> (Registry, mpsc::Receiver<u64>, mpsc::Sender<()>) {
        let (mut reg, started, resume) = stepped();
        reg.entry(7);
        reg.deliver(frame(7, 1, true));
        assert_eq!(started.recv().unwrap(), 1);
        for seq in 2..=4 {
            reg.deliver(frame(7, seq, false));
        }
        assert!(reg.streams[&7].awaiting_idr);
        resume.send(()).unwrap();
        assert_eq!(started.recv().unwrap(), 2);
        (reg, started, resume)
    }

    #[test]
    fn recheck_no_p_after_overflow_before_next_idr() {
        let (mut reg, started, resume) = fill_and_overflow();
        // Only one slot is available. P5 must not take it from IDR6.
        reg.deliver(frame(7, 5, false));
        reg.deliver(frame(7, 6, true));
        resume.send(()).unwrap();
        assert_eq!(started.recv().unwrap(), 3);
        resume.send(()).unwrap();
        assert_eq!(started.recv().unwrap(), 6);
        drop(resume);
        reg.reset();
    }

    #[test]
    fn recheck_recovered_stream_must_not_request_another_idr() {
        let (mut reg, started, resume) = fill_and_overflow();
        reg.deliver(frame(7, 5, true));
        resume.send(()).unwrap();
        assert_eq!(started.recv().unwrap(), 3);
        reg.deliver(frame(7, 6, false));
        resume.send(()).unwrap();
        assert_eq!(started.recv().unwrap(), 5);
        resume.send(()).unwrap();
        assert_eq!(started.recv().unwrap(), 6);
        // P6 started, so the IDR5 acknowledgment is already visible under the lock.
        let (requests, decoded) = reg.drain();
        drop(resume);
        reg.reset();
        assert!(decoded.contains(&(7, 5)));
        assert!(
            requests.is_empty(),
            "stale requests {requests:?}, decoded {decoded:?}"
        );
    }

    #[test]
    fn recheck_older_ack_must_not_cancel_a_newer_loss() {
        let (mut reg, _started, resume) = fill_and_overflow();
        // IDR1 completed after P4 overflowed. Its ACK cannot resolve that later gap.
        let (requests, decoded) = reg.drain();
        drop(resume);
        reg.reset();
        assert!(decoded.contains(&(7, 1)));
        assert_eq!(requests, vec![7]);
    }

    #[test]
    fn recheck_newer_loss_after_recovery_keeps_its_request() {
        let (mut reg, started, resume) = fill_and_overflow();
        reg.deliver(frame(7, 5, true));
        resume.send(()).unwrap();
        assert_eq!(started.recv().unwrap(), 3);
        // Worker parked on P3 with IDR5 queued: P6 queues, P7 overflows, P8/P9 are then rejected.
        // Every one of these losses is newer than IDR5, so its ack must not withdraw the request.
        reg.deliver(frame(7, 6, false));
        reg.deliver(frame(7, 7, false));
        resume.send(()).unwrap();
        assert_eq!(started.recv().unwrap(), 5);
        reg.deliver(frame(7, 8, false));
        reg.deliver(frame(7, 9, false));
        resume.send(()).unwrap();
        assert_eq!(started.recv().unwrap(), 6);
        let (requests, decoded) = reg.drain();
        drop(resume);
        reg.reset();
        assert!(decoded.contains(&(7, 5)));
        assert_eq!(requests, vec![7], "IDR5 must not cancel the loss of P9");
    }

    #[test]
    fn recheck_late_frame_after_unbind_must_not_recreate_worker() {
        let mut reg = Registry::new(Arc::new(wm::platform_decoder));
        reg.entry(3);
        reg.release(3);
        assert!(!reg.streams.contains_key(&3));
        reg.deliver(frame(3, 13, true));
        let recreated = reg.streams.get(&3).is_some_and(|e| e.worker.is_some());
        reg.reset();
        assert!(
            !recreated,
            "late frame spawned a new decoder worker for unbound stream 3"
        );
    }

    struct SequenceDecoder {
        outcomes: std::collections::VecDeque<WindowDecodeOutcome>,
        started: mpsc::Sender<(u8, u64)>,
    }

    impl WindowStreamDecoder for SequenceDecoder {
        fn decode(&mut self, frame: &WindowEncodedFrame) -> WindowDecodeOutcome {
            let _ = self.started.send((frame.stream_id, frame.frame_seq.0));
            self.outcomes
                .pop_front()
                .unwrap_or(WindowDecodeOutcome::Decoded)
        }
    }

    struct StepOutcomeDecoder {
        started: mpsc::Sender<u64>,
        resume: mpsc::Receiver<()>,
        fail_seq: Option<u64>,
    }

    impl WindowStreamDecoder for StepOutcomeDecoder {
        fn decode(&mut self, frame: &WindowEncodedFrame) -> WindowDecodeOutcome {
            self.started.send(frame.frame_seq.0).unwrap();
            let _ = self.resume.recv();
            if self.fail_seq == Some(frame.frame_seq.0) {
                WindowDecodeOutcome::NeedKeyframe
            } else {
                WindowDecodeOutcome::Decoded
            }
        }
    }

    #[test]
    fn a1_first_bind_idr_zero_withdraws_request() {
        let (mut reg, started) = registry_with(WindowDecodeOutcome::Decoded, Arc::default());
        reg.entry(7);
        reg.request_fresh_idr(7);
        reg.deliver(frame(7, 0, true));
        reg.deliver(frame(7, 1, false));
        expect_started(&started, (7, 0));
        expect_started(&started, (7, 1));
        assert_eq!(reg.drain(), (vec![], vec![(7, 0)]));
        assert_eq!(reg.drain(), (vec![], vec![]));
        reg.reset();
    }

    #[test]
    fn a2_seen_seq_zero_before_bind_requires_newer_idr() {
        let (mut reg, started) = registry_with(WindowDecodeOutcome::Decoded, Arc::default());
        // Observing frame 0 before bind records last_seq = 0 (distinct from unseen first bind).
        reg.deliver(frame(7, 0, false));
        assert!(reg.streams.is_empty());

        reg.entry(7);
        reg.request_fresh_idr(7);

        // Duplicate IDR 0 still acks (7, 0) but must not withdraw a Some(0) request.
        reg.deliver(frame(7, 0, true));
        reg.deliver(frame(7, 0, false));
        expect_started(&started, (7, 0));
        expect_started(&started, (7, 0));
        {
            let p = reg.pending.lock().unwrap();
            assert_eq!(p.requested_streams(), vec![7]);
            assert_eq!(p.idr_decoded, vec![(7, 0)]);
        }

        // A strictly newer IDR 1 satisfies the still-pending request and preserves ACK order.
        reg.deliver(frame(7, 1, true));
        reg.deliver(frame(7, 2, false));
        expect_started(&started, (7, 1));
        expect_started(&started, (7, 2));
        assert_eq!(reg.drain(), (vec![], vec![(7, 0), (7, 1)]));
        assert_eq!(reg.drain(), (vec![], vec![]));
        reg.reset();
    }

    #[test]
    fn a2_failed_seq_zero_decode_requires_newer_idr() {
        let (tx, started) = mpsc::channel();
        let outcomes = Mutex::new(Some(std::collections::VecDeque::from([
            WindowDecodeOutcome::NeedKeyframe,
            WindowDecodeOutcome::Decoded,
            WindowDecodeOutcome::Decoded,
            WindowDecodeOutcome::Decoded,
            WindowDecodeOutcome::Decoded,
        ])));
        let tx = Mutex::new(tx);
        let mut reg = Registry::new(Arc::new(move |_, _| {
            Box::new(SequenceDecoder {
                outcomes: outcomes.lock().unwrap().take().unwrap(),
                started: tx.lock().unwrap().clone(),
            })
        }));

        reg.entry(7);
        reg.request_fresh_idr(7);

        // Decoding frame 0 fails, upgrading the pending bound from None to Some(0).
        reg.deliver(frame(7, 0, true));
        expect_started(&started, (7, 0));

        // Duplicate IDR 0 decodes and acks, but 0 is not strictly greater than Some(0).
        reg.deliver(frame(7, 0, true));
        reg.deliver(frame(7, 0, false));
        expect_started(&started, (7, 0));
        expect_started(&started, (7, 0));
        {
            let p = reg.pending.lock().unwrap();
            assert_eq!(p.requested_streams(), vec![7]);
            assert_eq!(p.idr_decoded, vec![(7, 0)]);
        }

        // IDR 1 (> 0) satisfies the still-pending request.
        reg.deliver(frame(7, 1, true));
        reg.deliver(frame(7, 2, false));
        expect_started(&started, (7, 1));
        expect_started(&started, (7, 2));
        assert_eq!(reg.drain(), (vec![], vec![(7, 0), (7, 1)]));
        assert_eq!(reg.drain(), (vec![], vec![]));
        reg.reset();
    }

    #[test]
    fn a3_overflow_late_ack_recovery_and_later_drop_separate_polls() {
        // Poll 1: late IDR 1 after P4 overflow must not clear the newer loss.
        let (mut reg, _started, resume) = fill_and_overflow();
        assert_eq!(reg.drain(), (vec![7], vec![(7, 1)]));
        assert_eq!(reg.drain(), (vec![], vec![]));
        drop(resume);
        reg.reset();

        // Poll 2 & 3: IDR 5 resolves P4 with no stale request, then a later P7 loss still requests recovery.
        let (start, started) = mpsc::channel();
        let (resume, tick) = mpsc::channel();
        let dec = Mutex::new(Some(StepOutcomeDecoder {
            started: start,
            resume: tick,
            fail_seq: Some(7),
        }));
        let mut reg = Registry::new(Arc::new(move |_, _| {
            Box::new(dec.lock().unwrap().take().unwrap())
        }));
        reg.entry(7);
        reg.deliver(frame(7, 1, true));
        assert_eq!(started.recv().unwrap(), 1);
        for seq in 2..=4 {
            reg.deliver(frame(7, seq, false));
        }
        assert!(reg.streams[&7].awaiting_idr);
        resume.send(()).unwrap();
        assert_eq!(started.recv().unwrap(), 2);
        reg.deliver(frame(7, 5, true));
        resume.send(()).unwrap();
        assert_eq!(started.recv().unwrap(), 3);
        reg.deliver(frame(7, 6, false));
        resume.send(()).unwrap();
        assert_eq!(started.recv().unwrap(), 5);
        resume.send(()).unwrap();
        assert_eq!(started.recv().unwrap(), 6);
        assert_eq!(reg.drain(), (vec![], vec![(7, 1), (7, 5)]));

        reg.deliver(frame(7, 7, false));
        reg.deliver(frame(7, 8, false));
        resume.send(()).unwrap();
        assert_eq!(started.recv().unwrap(), 7);
        resume.send(()).unwrap();
        assert_eq!(started.recv().unwrap(), 8);
        assert_eq!(reg.drain(), (vec![7], vec![]));
        assert_eq!(reg.drain(), (vec![], vec![]));
        drop(resume);
        reg.reset();
    }

    #[test]
    fn a4_first_bind_isolated_from_other_stream_and_reset_allows_seq_zero() {
        let gate = Arc::new(Mutex::new(()));
        let (tx, started) = mpsc::channel();
        let gate8 = gate.clone();
        let mut reg = Registry::new(Arc::new(move |sid, _| {
            Box::new(Scripted {
                started: tx.clone(),
                outcome: WindowDecodeOutcome::Decoded,
                gate: if sid == 8 {
                    gate8.clone()
                } else {
                    Arc::default()
                },
            })
        }));
        reg.entry(7);
        reg.request_fresh_idr(7);
        // A real loss on another stream must survive the first stream's recovery.
        let held = gate.lock().unwrap();
        reg.entry(8);
        reg.deliver(frame(8, 0, true));
        expect_started(&started, (8, 0));
        for seq in 1..=(STREAM_QUEUE_DEPTH as u64 + 1) {
            reg.deliver(frame(8, seq, false));
        }
        reg.deliver(frame(7, 0, true));
        reg.deliver(frame(7, 1, false));
        expect_started(&started, (7, 0));
        expect_started(&started, (7, 1));
        assert_eq!(reg.drain(), (vec![8], vec![(7, 0)]));
        reg.reset();
        drop(held);
        assert!(reg.last_seq.is_empty());

        reg.entry(7);
        reg.request_fresh_idr(7);
        reg.deliver(frame(7, 0, true));
        reg.deliver(frame(7, 1, false));
        expect_started(&started, (7, 0));
        expect_started(&started, (7, 1));
        assert_eq!(reg.drain(), (vec![], vec![(7, 0)]));
    }

    #[test]
    fn a5_first_bind_without_frames_emits_request_once() {
        let (mut reg, _started) = registry_with(WindowDecodeOutcome::Decoded, Arc::default());
        reg.entry(7);
        reg.request_fresh_idr(7);
        assert_eq!(reg.drain(), (vec![7], vec![]));
        assert_eq!(reg.drain(), (vec![], vec![]));
        assert_eq!(reg.drain(), (vec![], vec![]));
        assert!(reg.pending.lock().unwrap().requested_streams().is_empty());
        reg.reset();
    }

    #[test]
    fn pending_signals_merge_bounds_and_clear_metadata_on_drain() {
        let mut pending = wm::PendingSignals::default();

        // None upgrades to Some(n), and None never downgrades an existing Some(n).
        pending.request(7, None);
        pending.request(7, Some(3));
        pending.request(7, None);
        pending.request(7, Some(1));
        pending.ack(7, 3);
        assert_eq!(pending.requested_streams(), vec![7]);
        pending.ack(7, 4);
        assert!(pending.requested_streams().is_empty());
        assert_eq!(
            pending.drain_with_clock(&wm::RecoveryClock::Monotonic),
            (vec![], vec![(7, 3), (7, 4)])
        );

        // Draining clears request metadata so a later first-bind (None) is not polluted by prior bounds.
        pending.request(7, Some(9));
        pending.request(8, Some(2));
        assert_eq!(
            pending.drain_with_clock(&wm::RecoveryClock::Monotonic),
            (vec![7, 8], vec![])
        );
        pending.request(7, None);
        pending.ack(7, 0);
        assert_eq!(
            pending.drain_with_clock(&wm::RecoveryClock::Monotonic),
            (vec![], vec![(7, 0)])
        );
    }
}

#[path = "window_media/binding_tests.rs"]
mod binding_tests;
#[path = "window_media/recovery_tests.rs"]
mod recovery_tests;
