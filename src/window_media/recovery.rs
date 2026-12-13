//! Bounded in-flight IDR recovery tracking and deferral window for window streams.

use std::collections::HashMap;
#[cfg(test)]
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{WindowDecodeOutcome, STREAM_QUEUE_DEPTH};

/// Maximum in-flight IDRs tracked per stream binding: 1 actively decoding +
/// [`STREAM_QUEUE_DEPTH`] queued.
pub(super) const MAX_INFLIGHT_IDRS: usize = STREAM_QUEUE_DEPTH + 1;

/// Maximum time a pending IDR request may be deferred while a qualifying in-flight IDR is
/// queued or decoding, aligned with core's stall watchdog budget.
pub(super) const MAX_IDR_DEFERRAL: Duration =
    Duration::from_micros(rc_session::watchdog::DEFAULT_STALL_US as u64);

/// Monotonic clock source used for IDR deferral deadlines (real monotonic clock in production,
/// injectable manual clock in tests).
pub(super) enum RecoveryClock {
    Monotonic,
    #[cfg(test)]
    Manual(Arc<Mutex<Instant>>),
}

impl RecoveryClock {
    pub(super) fn now(&self) -> Instant {
        match self {
            Self::Monotonic => Instant::now(),
            #[cfg(test)]
            Self::Manual(now) => *now.lock().unwrap_or_else(|e| e.into_inner()),
        }
    }
}

#[inline]
fn idr_satisfies(after_seq: Option<u64>, idr_seq: u64) -> bool {
    match after_seq {
        None => true,
        Some(loss) => idr_seq > loss,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InflightIdr {
    seq: u64,
    enqueued_at: Instant,
}

#[derive(Default)]
struct StreamInflightIdrs {
    len: usize,
    slots: [Option<InflightIdr>; MAX_INFLIGHT_IDRS],
}

impl StreamInflightIdrs {
    fn push(&mut self, idr: InflightIdr) {
        if self.len < MAX_INFLIGHT_IDRS {
            self.slots[self.len] = Some(idr);
            self.len += 1;
        } else {
            self.slots.copy_within(1.., 0);
            self.slots[MAX_INFLIGHT_IDRS - 1] = Some(idr);
        }
    }

    fn remove_first(&mut self, seq: u64) {
        let Some(idx) = self.slots[..self.len]
            .iter()
            .position(|slot| slot.is_some_and(|c| c.seq == seq))
        else {
            return;
        };
        self.slots.copy_within((idx + 1)..self.len, idx);
        self.len -= 1;
        self.slots[self.len] = None;
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn earliest_satisfying(&self, after_seq: Option<u64>) -> Option<Instant> {
        self.slots[..self.len]
            .iter()
            .flatten()
            .filter(|c| idr_satisfies(after_seq, c.seq))
            .map(|c| c.enqueued_at)
            .min()
    }
}

fn earliest_satisfying(
    inflight: &HashMap<u8, StreamInflightIdrs>,
    stream_id: u8,
    after_seq: Option<u64>,
) -> Option<Instant> {
    inflight
        .get(&stream_id)
        .and_then(|entry| entry.earliest_satisfying(after_seq))
}

#[derive(Debug, Clone, Copy)]
struct PendingIdrRequest {
    stream_id: u8,
    after_seq: Option<u64>,
    defer_since: Option<Instant>,
}

#[derive(Default)]
pub(crate) struct PendingSignals {
    /// Pending IDR requests in insertion order.
    /// Missing entry means no pending request; `None` means first bind with no frames seen yet;
    /// `Some(n)` means an IDR must have `frame_seq > n`.
    idr_requests: Vec<PendingIdrRequest>,
    pub(super) idr_decoded: Vec<(u8, u64)>,
    /// Successfully enqueued IDRs not yet finished by their stream worker (bounded to
    /// [`MAX_INFLIGHT_IDRS`] per stream).
    inflight_idrs: HashMap<u8, StreamInflightIdrs>,
}

impl PendingSignals {
    pub(super) fn purge(&mut self, stream_id: u8) {
        self.idr_requests.retain(|req| req.stream_id != stream_id);
        self.idr_decoded.retain(|(id, _)| *id != stream_id);
        self.inflight_idrs.remove(&stream_id);
    }

    /// Records a successfully enqueued IDR candidate. Starts the non-sliding deferral clock
    /// if a pending request exists for `stream_id`, is satisfied by `seq`, and has not started
    /// deferring yet.
    pub(super) fn note_idr_enqueued(&mut self, stream_id: u8, seq: u64, enqueued_at: Instant) {
        let candidate = InflightIdr { seq, enqueued_at };
        self.inflight_idrs
            .entry(stream_id)
            .or_default()
            .push(candidate);
        if let Some(req) = self.idr_requests.iter_mut().find(|req| {
            req.stream_id == stream_id
                && req.defer_since.is_none()
                && idr_satisfies(req.after_seq, seq)
        }) {
            req.defer_since = Some(enqueued_at);
        }
    }

    /// Records that `stream_id` needs an IDR. `None` represents a first bind with no frames seen
    /// yet (any decoded IDR satisfies it); `Some(n)` requires an IDR strictly newer than `n`.
    pub(super) fn request(&mut self, stream_id: u8, after_seq: Option<u64>) {
        if let Some(existing) = self
            .idr_requests
            .iter_mut()
            .find(|req| req.stream_id == stream_id)
        {
            // None (no frame yet) sorts before every observed sequence, including zero.
            existing.after_seq = existing.after_seq.max(after_seq);
        } else {
            let defer_since = earliest_satisfying(&self.inflight_idrs, stream_id, after_seq);
            self.idr_requests.push(PendingIdrRequest {
                stream_id,
                after_seq,
                defer_since,
            });
        }
    }

    /// Records a decoded IDR and withdraws the pending request it supersedes.
    pub(super) fn ack(&mut self, stream_id: u8, idr_seq: u64) {
        self.idr_decoded.push((stream_id, idr_seq));
        self.idr_requests
            .retain(|req| req.stream_id != stream_id || !idr_satisfies(req.after_seq, idr_seq));
    }

    /// Completes one in-flight IDR candidate (FIFO by sequence number) and applies its decode
    /// outcome.
    pub(super) fn finish_idr(&mut self, stream_id: u8, seq: u64, outcome: WindowDecodeOutcome) {
        self.remove_inflight_idr(stream_id, seq);
        match outcome {
            WindowDecodeOutcome::Decoded => self.ack(stream_id, seq),
            WindowDecodeOutcome::NeedKeyframe => self.request(stream_id, Some(seq)),
            WindowDecodeOutcome::Skipped | WindowDecodeOutcome::NoSurface => {}
        }
    }

    fn remove_inflight_idr(&mut self, stream_id: u8, seq: u64) {
        if let Some(entry) = self.inflight_idrs.get_mut(&stream_id) {
            entry.remove_first(seq);
            if entry.is_empty() {
                self.inflight_idrs.remove(&stream_id);
            }
        }
    }

    pub(super) fn drain_with_clock(&mut self, clock: &RecoveryClock) -> (Vec<u8>, Vec<(u8, u64)>) {
        let decoded = std::mem::take(&mut self.idr_decoded);
        if self.idr_requests.is_empty() {
            return (Vec::new(), decoded);
        }
        let inflight = &self.inflight_idrs;
        let mut now: Option<Instant> = None;
        let mut requests = Vec::new();
        self.idr_requests.retain_mut(|req| {
            let Some(first_candidate_at) =
                earliest_satisfying(inflight, req.stream_id, req.after_seq)
            else {
                requests.push(req.stream_id);
                return false;
            };
            let defer_since = *req.defer_since.get_or_insert(first_candidate_at);
            let current = *now.get_or_insert_with(|| clock.now());
            if current.saturating_duration_since(defer_since) >= MAX_IDR_DEFERRAL {
                requests.push(req.stream_id);
                false
            } else {
                true
            }
        });
        (requests, decoded)
    }

    #[cfg(test)]
    pub(super) fn requested_streams(&self) -> Vec<u8> {
        self.idr_requests.iter().map(|req| req.stream_id).collect()
    }

    #[cfg(test)]
    pub(super) fn inflight_idr_seqs(&self, stream_id: u8) -> Vec<u64> {
        let Some(entry) = self.inflight_idrs.get(&stream_id) else {
            return vec![];
        };
        entry.slots.iter().flatten().map(|c| c.seq).collect()
    }
}
