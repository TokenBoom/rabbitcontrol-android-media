use std::collections::VecDeque;
use std::time::Instant;

use super::*;
use crate::window_media::recovery::{RecoveryClock, MAX_IDR_DEFERRAL, MAX_INFLIGHT_IDRS};
use crate::window_media::PendingSignals;

#[derive(Clone)]
struct ManualClock {
    now: Arc<Mutex<Instant>>,
}

impl ManualClock {
    fn new() -> Self {
        Self {
            now: Arc::new(Mutex::new(Instant::now())),
        }
    }

    fn advance(&self, delta: Duration) {
        let mut guard = self.now.lock().unwrap_or_else(|e| e.into_inner());
        *guard += delta;
    }

    fn clock(&self) -> RecoveryClock {
        RecoveryClock::Manual(Arc::clone(&self.now))
    }
}

struct PermitDecoder {
    started: mpsc::Sender<(u8, u64)>,
    permits: mpsc::Receiver<WindowDecodeOutcome>,
}

impl WindowStreamDecoder for PermitDecoder {
    fn decode(&mut self, frame: &WindowEncodedFrame) -> WindowDecodeOutcome {
        let _ = self.started.send((frame.stream_id, frame.frame_seq.0));
        self.permits.recv().unwrap_or(WindowDecodeOutcome::Decoded)
    }
}

type PermitHandle = (mpsc::Receiver<(u8, u64)>, mpsc::Sender<WindowDecodeOutcome>);

fn stepped_with_clock() -> (Registry, ManualClock, PermitHandle) {
    let (reg, clock, mut handles) = stepped_bindings_with_clock(1);
    (reg, clock, handles.pop().unwrap())
}

fn stepped_bindings_with_clock(count: usize) -> (Registry, ManualClock, Vec<PermitHandle>) {
    let clock = ManualClock::new();
    let mut decoders = VecDeque::with_capacity(count);
    let mut handles = Vec::with_capacity(count);
    for _ in 0..count {
        let (start_tx, started) = mpsc::channel();
        let (permit_tx, permit_rx) = mpsc::channel();
        decoders.push_back(PermitDecoder {
            started: start_tx,
            permits: permit_rx,
        });
        handles.push((started, permit_tx));
    }
    let decoders = Mutex::new(decoders);
    let reg = Registry::with_clock(
        Arc::new(move |_, _| {
            Box::new(
                decoders
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("unexpected extra decoder binding"),
            )
        }),
        clock.clock(),
    );
    (reg, clock, handles)
}

/// Parks the worker on P3 with an empty queue and a pending `Some(4)` overflow request.
fn overflow_p4_ready_for_idr(
    reg: &mut Registry,
    started: &mpsc::Receiver<(u8, u64)>,
    permits: &mpsc::Sender<WindowDecodeOutcome>,
) {
    reg.entry(7);
    reg.deliver(frame(7, 1, false));
    expect_started(started, (7, 1));
    for seq in 2..=4 {
        reg.deliver(frame(7, seq, false));
    }
    assert!(reg.streams[&7].awaiting_idr);
    permits.send(WindowDecodeOutcome::Decoded).unwrap();
    expect_started(started, (7, 2));
    permits.send(WindowDecodeOutcome::Decoded).unwrap();
    expect_started(started, (7, 3));
}

#[test]
fn queued_and_decoding_idr_defers_request_until_decoded_ack() {
    let (mut reg, _clock, (started, permits)) = stepped_with_clock();
    reg.entry(7);
    reg.deliver(frame(7, 1, true));
    expect_started(&started, (7, 1));
    for seq in 2..=4 {
        reg.deliver(frame(7, seq, false));
    }
    assert!(reg.streams[&7].awaiting_idr);

    // Complete IDR 1 -> worker moves to P2; queue holds [P3], so IDR 5 queues behind P3.
    permits.send(WindowDecodeOutcome::Decoded).unwrap();
    expect_started(&started, (7, 2));
    reg.deliver(frame(7, 5, true));
    assert!(!reg.streams[&7].awaiting_idr);
    assert_eq!(reg.pending.lock().unwrap().inflight_idr_seqs(7), vec![5]);

    // Poll while IDR 5 is still queued: IDR 1 ack drains, but stream 7's request is deferred.
    assert_eq!(reg.drain(), (vec![], vec![(7, 1)]));
    assert_eq!(reg.drain(), (vec![], vec![]));

    // Advance worker to P3, queue P6 behind IDR 5, then advance worker into decoding IDR 5.
    permits.send(WindowDecodeOutcome::Decoded).unwrap();
    expect_started(&started, (7, 3));
    reg.deliver(frame(7, 6, false));
    permits.send(WindowDecodeOutcome::Decoded).unwrap();
    expect_started(&started, (7, 5));

    // Poll while IDR 5 is actively decoding: still deferred, no spurious request emitted.
    assert_eq!(reg.drain(), (vec![], vec![]));

    // Release IDR 5 with Decoded; once P6 starts, IDR 5's ack and withdrawal are committed.
    permits.send(WindowDecodeOutcome::Decoded).unwrap();
    expect_started(&started, (7, 6));
    assert_eq!(reg.drain(), (vec![], vec![(7, 5)]));
    assert_eq!(reg.drain(), (vec![], vec![]));
    assert!(reg.pending.lock().unwrap().inflight_idr_seqs(7).is_empty());

    drop(permits);
    reg.reset();
}

#[test]
fn no_qualifying_candidate_emits_request_immediately() {
    // Case 1: overflow with no IDR candidate in flight.
    let (mut reg, _clock, (started, permits)) = stepped_with_clock();
    overflow_p4_ready_for_idr(&mut reg, &started, &permits);
    assert_eq!(reg.drain(), (vec![7], vec![]));
    assert_eq!(reg.drain(), (vec![], vec![]));
    drop(permits);
    reg.reset();

    // Case 2: rebind after seeing seq 5; a stale IDR 5 in flight does not satisfy Some(5).
    let (mut reg, _clock, (started, permits)) = stepped_with_clock();
    reg.deliver(frame(7, 5, false));
    reg.entry(7);
    reg.request_fresh_idr(7);
    reg.deliver(frame(7, 5, true));
    expect_started(&started, (7, 5));
    assert_eq!(reg.pending.lock().unwrap().inflight_idr_seqs(7), vec![5]);
    assert_eq!(reg.drain(), (vec![7], vec![]));
    assert_eq!(reg.drain(), (vec![], vec![]));
    drop(permits);
    reg.reset();
}

#[test]
fn newer_drop_while_candidate_inflight_is_not_deferred_or_hidden() {
    // Subcase A: polling after P7 overflows while IDR 5 is still in flight emits immediately.
    let (mut reg, _clock, (started, permits)) = stepped_with_clock();
    overflow_p4_ready_for_idr(&mut reg, &started, &permits);
    reg.deliver(frame(7, 5, true));
    assert_eq!(reg.drain(), (vec![], vec![]));
    reg.deliver(frame(7, 6, false));
    reg.deliver(frame(7, 7, false));
    assert!(reg.streams[&7].awaiting_idr);

    assert_eq!(reg.drain(), (vec![7], vec![]));
    assert_eq!(reg.drain(), (vec![], vec![]));

    permits.send(WindowDecodeOutcome::Decoded).unwrap();
    expect_started(&started, (7, 5));
    permits.send(WindowDecodeOutcome::Decoded).unwrap();
    expect_started(&started, (7, 6));
    assert_eq!(reg.drain(), (vec![], vec![(7, 5)]));
    drop(permits);
    reg.reset();

    // Subcase B: if IDR 5 completes before polling, its older ACK still cannot hide P7's drop.
    let (mut reg, _clock, (started, permits)) = stepped_with_clock();
    overflow_p4_ready_for_idr(&mut reg, &started, &permits);
    reg.deliver(frame(7, 5, true));
    reg.deliver(frame(7, 6, false));
    reg.deliver(frame(7, 7, false));

    permits.send(WindowDecodeOutcome::Decoded).unwrap();
    expect_started(&started, (7, 5));
    permits.send(WindowDecodeOutcome::Decoded).unwrap();
    expect_started(&started, (7, 6));
    assert_eq!(reg.drain(), (vec![7], vec![(7, 5)]));
    assert_eq!(reg.drain(), (vec![], vec![]));
    drop(permits);
    reg.reset();
}

#[test]
fn candidate_idr_need_keyframe_merges_seq_and_releases_request() {
    let (mut reg, _clock, (started, permits)) = stepped_with_clock();
    overflow_p4_ready_for_idr(&mut reg, &started, &permits);
    reg.deliver(frame(7, 5, true));
    permits.send(WindowDecodeOutcome::Decoded).unwrap();
    expect_started(&started, (7, 5));
    assert_eq!(reg.drain(), (vec![], vec![]));

    // Queue P6 as a synchronization probe, then fail IDR 5 with NeedKeyframe.
    reg.deliver(frame(7, 6, false));
    permits.send(WindowDecodeOutcome::NeedKeyframe).unwrap();
    expect_started(&started, (7, 6));
    assert!(reg.pending.lock().unwrap().inflight_idr_seqs(7).is_empty());

    // Failure merged bound to Some(5), so a duplicate IDR 5 cannot defer the pending request.
    reg.deliver(frame(7, 5, true));
    assert_eq!(reg.drain(), (vec![7], vec![]));
    assert_eq!(reg.drain(), (vec![], vec![]));

    drop(permits);
    reg.reset();
}

#[test]
fn candidate_idr_skipped_and_no_surface_drop_candidate_and_release_request() {
    for outcome in [WindowDecodeOutcome::Skipped, WindowDecodeOutcome::NoSurface] {
        let (mut reg, _clock, (started, permits)) = stepped_with_clock();
        reg.entry(7);
        reg.request_fresh_idr(7);
        reg.deliver(frame(7, 5, true));
        expect_started(&started, (7, 5));
        assert_eq!(reg.drain(), (vec![], vec![]));

        reg.deliver(frame(7, 6, false));
        permits.send(outcome).unwrap();
        expect_started(&started, (7, 6));
        assert!(reg.pending.lock().unwrap().inflight_idr_seqs(7).is_empty());

        // Non-ack outcome removes the candidate without acknowledging, releasing the request.
        assert_eq!(reg.drain(), (vec![7], vec![]));
        assert_eq!(reg.drain(), (vec![], vec![]));
        drop(permits);
        reg.reset();
    }
}

#[test]
fn full_queue_rejected_idr_does_not_become_candidate() {
    let (mut reg, _clock, (started, permits)) = stepped_with_clock();
    reg.entry(7);
    reg.deliver(frame(7, 1, false));
    expect_started(&started, (7, 1));
    reg.deliver(frame(7, 2, false));
    reg.deliver(frame(7, 3, false));
    reg.deliver(frame(7, 4, false));

    // Channel is still full [P2, P3]: IDR 5 is rejected and must not be tracked as a candidate.
    reg.deliver(frame(7, 5, true));
    assert!(reg.streams[&7].awaiting_idr);
    assert!(reg.pending.lock().unwrap().inflight_idr_seqs(7).is_empty());
    assert_eq!(reg.drain(), (vec![7], vec![]));
    assert_eq!(reg.drain(), (vec![], vec![]));

    drop(permits);
    reg.reset();
}

#[test]
fn deferral_timeout_emits_once_and_does_not_slide() {
    let (mut reg, clock, (started, permits)) = stepped_with_clock();
    overflow_p4_ready_for_idr(&mut reg, &started, &permits);

    // Enqueue first qualifying candidate IDR 5 at t0 and park the worker on it.
    reg.deliver(frame(7, 5, true));
    permits.send(WindowDecodeOutcome::Decoded).unwrap();
    expect_started(&started, (7, 5));

    let step = Duration::from_millis(200);
    clock.advance(step);
    assert_eq!(reg.drain(), (vec![], vec![]));

    // A second candidate, duplicate request, and repeated polls must not slide the deadline.
    reg.deliver(frame(7, 6, true));
    reg.pending.lock().unwrap().request(7, Some(4));
    assert_eq!(reg.drain(), (vec![], vec![]));

    clock.advance(MAX_IDR_DEFERRAL - step - Duration::from_micros(1));
    assert_eq!(reg.drain(), (vec![], vec![]));

    // Reaching exact t0 + DEFAULT_STALL_US releases the request once.
    clock.advance(Duration::from_micros(1));
    assert_eq!(reg.drain(), (vec![7], vec![]));

    // Later polls after expiry must not re-emit the already-released request.
    clock.advance(Duration::from_millis(250));
    assert_eq!(reg.drain(), (vec![], vec![]));

    drop(permits);
    reg.reset();
}

#[test]
fn consecutive_idrs_continue_observing_and_fifo_duplicates() {
    // Subcase A: IDR 5 fails (merging Some(5)), while queued IDR 6 still satisfies Some(5).
    let (mut reg, clock, (started, permits)) = stepped_with_clock();
    overflow_p4_ready_for_idr(&mut reg, &started, &permits);
    reg.deliver(frame(7, 5, true));
    permits.send(WindowDecodeOutcome::Decoded).unwrap();
    expect_started(&started, (7, 5));
    clock.advance(Duration::from_millis(100));
    reg.deliver(frame(7, 6, true));
    assert_eq!(reg.drain(), (vec![], vec![]));

    permits.send(WindowDecodeOutcome::NeedKeyframe).unwrap();
    expect_started(&started, (7, 6));
    assert_eq!(reg.pending.lock().unwrap().inflight_idr_seqs(7), vec![6]);
    assert_eq!(reg.drain(), (vec![], vec![]));

    reg.deliver(frame(7, 7, false));
    permits.send(WindowDecodeOutcome::Decoded).unwrap();
    expect_started(&started, (7, 7));
    assert_eq!(reg.drain(), (vec![], vec![(7, 6)]));
    assert!(reg.pending.lock().unwrap().inflight_idr_seqs(7).is_empty());
    drop(permits);
    reg.reset();

    // Subcase B: duplicate IDR seqs are removed one at a time in FIFO order.
    let (mut reg, _clock, (started, permits)) = stepped_with_clock();
    reg.entry(7);
    reg.request_fresh_idr(7);
    reg.deliver(frame(7, 5, true));
    expect_started(&started, (7, 5));
    reg.deliver(frame(7, 5, true));
    assert_eq!(reg.pending.lock().unwrap().inflight_idr_seqs(7), vec![5, 5]);

    permits.send(WindowDecodeOutcome::Skipped).unwrap();
    expect_started(&started, (7, 5));
    assert_eq!(reg.pending.lock().unwrap().inflight_idr_seqs(7), vec![5]);
    assert_eq!(reg.drain(), (vec![], vec![]));

    reg.deliver(frame(7, 6, false));
    permits.send(WindowDecodeOutcome::Decoded).unwrap();
    expect_started(&started, (7, 6));
    assert_eq!(reg.drain(), (vec![], vec![(7, 5)]));
    assert!(reg.pending.lock().unwrap().inflight_idr_seqs(7).is_empty());
    drop(permits);
    reg.reset();
}

#[test]
fn deferred_stream_does_not_block_other_stream_requests() {
    let (mut reg, _clock, mut handles) = stepped_bindings_with_clock(2);
    let (started7, permits7) = handles.remove(0);
    let (_started8, permits8) = handles.remove(0);

    reg.entry(7);
    reg.request_fresh_idr(7);
    reg.deliver(frame(7, 5, true));
    expect_started(&started7, (7, 5));

    reg.entry(8);
    reg.request_fresh_idr(8);

    // Stream 7 is deferred while decoding IDR 5; stream 8 has no candidate and emits at once.
    assert_eq!(reg.drain(), (vec![8], vec![]));
    assert_eq!(reg.drain(), (vec![], vec![]));

    reg.deliver(frame(7, 6, false));
    permits7.send(WindowDecodeOutcome::Decoded).unwrap();
    expect_started(&started7, (7, 6));
    assert_eq!(reg.drain(), (vec![], vec![(7, 5)]));

    drop(permits7);
    drop(permits8);
    reg.reset();
}

#[test]
fn unbind_rebind_and_reset_purge_candidates_and_ignore_retired_worker() {
    let (mut reg, _clock, mut handles) = stepped_bindings_with_clock(3);
    let (started1, permits1) = handles.remove(0);
    let (started2, permits2) = handles.remove(0);
    let (started3, permits3) = handles.remove(0);

    // Phase 1: unbind while worker #1 is decoding IDR 5, then rebind with IDR 6.
    reg.entry(7);
    reg.request_fresh_idr(7);
    reg.deliver(frame(7, 5, true));
    expect_started(&started1, (7, 5));
    assert_eq!(reg.drain(), (vec![], vec![]));

    reg.release(7);
    assert!(reg.pending.lock().unwrap().inflight_idr_seqs(7).is_empty());
    assert!(reg.pending.lock().unwrap().requested_streams().is_empty());

    reg.entry(7);
    reg.request_fresh_idr(7);
    reg.deliver(frame(7, 6, true));
    expect_started(&started2, (7, 6));

    // Let retired worker #1 finish and exit: its liveness check prevents touching binding #2.
    let retired1 = std::mem::take(&mut reg.retired);
    permits1.send(WindowDecodeOutcome::Decoded).unwrap();
    drop(permits1);
    for (_, entry) in retired1 {
        drop(entry.tx);
        if let Some(handle) = entry.worker {
            handle.join().unwrap();
        }
    }
    assert_eq!(reg.pending.lock().unwrap().inflight_idr_seqs(7), vec![6]);
    assert_eq!(reg.drain(), (vec![], vec![]));

    reg.deliver(frame(7, 7, false));
    permits2.send(WindowDecodeOutcome::Decoded).unwrap();
    expect_started(&started2, (7, 7));
    assert_eq!(reg.drain(), (vec![], vec![(7, 6)]));

    // Phase 2: reset while worker #2 is decoding IDR 8, then bind #3 with the same seq 8.
    reg.deliver(frame(7, 8, true));
    permits2.send(WindowDecodeOutcome::Decoded).unwrap();
    expect_started(&started2, (7, 8));

    reg.reset();
    assert!(reg.pending.lock().unwrap().inflight_idr_seqs(7).is_empty());
    assert!(reg.pending.lock().unwrap().requested_streams().is_empty());

    reg.entry(7);
    reg.request_fresh_idr(7);
    reg.deliver(frame(7, 8, true));
    expect_started(&started3, (7, 8));

    // Retired worker #2 returning NeedKeyframe on seq 8 must not clear or pollute binding #3.
    let retired2 = std::mem::take(&mut reg.retired);
    permits2.send(WindowDecodeOutcome::NeedKeyframe).unwrap();
    drop(permits2);
    for (_, entry) in retired2 {
        drop(entry.tx);
        if let Some(handle) = entry.worker {
            handle.join().unwrap();
        }
    }
    assert_eq!(reg.pending.lock().unwrap().inflight_idr_seqs(7), vec![8]);
    assert_eq!(reg.drain(), (vec![], vec![]));

    reg.deliver(frame(7, 9, false));
    permits3.send(WindowDecodeOutcome::Decoded).unwrap();
    expect_started(&started3, (7, 9));
    assert_eq!(reg.drain(), (vec![], vec![(7, 8)]));

    drop(permits3);
    reg.reset();
}

#[test]
fn pre_enqueued_idr_before_p_need_keyframe_uses_enqueue_time() {
    let (mut reg, clock, (started, permits)) = stepped_with_clock();
    reg.entry(7);
    reg.deliver(frame(7, 3, false));
    expect_started(&started, (7, 3));

    // Enqueue IDR 5 at t0 before any request exists, then fail P3 at t0 + 200ms.
    reg.deliver(frame(7, 5, true));
    let wait = Duration::from_millis(200);
    clock.advance(wait);
    permits.send(WindowDecodeOutcome::NeedKeyframe).unwrap();
    expect_started(&started, (7, 5));

    assert_eq!(reg.drain(), (vec![], vec![]));
    clock.advance(MAX_IDR_DEFERRAL - wait - Duration::from_micros(1));
    assert_eq!(reg.drain(), (vec![], vec![]));

    // Deadline is anchored at t0 (IDR 5's enqueue time), not t0 + 200ms.
    clock.advance(Duration::from_micros(1));
    assert_eq!(reg.drain(), (vec![7], vec![]));
    clock.advance(Duration::from_millis(100));
    assert_eq!(reg.drain(), (vec![], vec![]));

    drop(permits);
    reg.reset();
}

#[test]
fn inflight_candidates_bounded_to_max_three() {
    assert_eq!(MAX_INFLIGHT_IDRS, 3);
    assert_eq!(
        MAX_IDR_DEFERRAL,
        Duration::from_micros(u64::from(rc_session::watchdog::DEFAULT_STALL_US))
    );
    let mut pending = PendingSignals::default();
    let t0 = Instant::now();
    for seq in 10..=13 {
        pending.note_idr_enqueued(7, seq, t0);
    }
    assert_eq!(pending.inflight_idr_seqs(7), vec![11, 12, 13]);
    pending.purge(7);
    assert!(pending.inflight_idr_seqs(7).is_empty());
}

#[test]
fn disconnected_worker_idr_releases_without_deadlock_or_candidate() {
    let (mut reg, _clock, (_started, permits)) = stepped_with_clock();
    reg.entry(7);
    reg.request_fresh_idr(7);

    // Stop the worker without releasing the stream entry so the next IDR hits Disconnected.
    reg.streams[&7]
        .alive
        .store(false, std::sync::atomic::Ordering::Release);
    reg.deliver(frame(7, 1, false));
    if let Some(handle) = reg.streams.get_mut(&7).and_then(|e| e.worker.take()) {
        handle.join().unwrap();
    }

    reg.deliver(frame(7, 2, true));
    assert!(!reg.streams.contains_key(&7));
    assert!(reg.pending.lock().unwrap().inflight_idr_seqs(7).is_empty());
    assert_eq!(reg.drain(), (vec![], vec![]));

    drop(permits);
    reg.reset();
}
