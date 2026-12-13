use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rc_session::WindowEncodedFrame;

use super::frame;
use crate::window_media::binding::{
    attach_window_in, detach_window_in, dispatch_window_surface_attach, format_spawn_failure_event,
    spawn_worker_thread, try_emit_throttled_with, AttachOutcome, SurfaceTracker, WindowSurface,
    WindowSurfaceAttachDispatch, WindowSurfaceSlot, LOG_THROTTLE_UNSET,
    WINDOW_MEDIA_LOG_COOLDOWN_MS,
};
use crate::window_media::{
    with_locked_registry, Registry, StreamResources, WindowDecodeOutcome, WindowStreamDecoder,
};

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RenderedFrame {
    stream_id: u8,
    seq: u64,
    surface: Option<(u64, u64)>,
}

struct TrackingDecoder {
    stream_id: u8,
    surface: Arc<WindowSurfaceSlot>,
    rendered: mpsc::Sender<RenderedFrame>,
    permits: Option<mpsc::Receiver<WindowDecodeOutcome>>,
    on_drop: Option<mpsc::Sender<u8>>,
}

impl WindowStreamDecoder for TrackingDecoder {
    fn decode(&mut self, frame: &WindowEncodedFrame) -> WindowDecodeOutcome {
        let surface = self.surface.current_tracked();
        let _ = self.rendered.send(RenderedFrame {
            stream_id: frame.stream_id,
            seq: frame.frame_seq.0,
            surface,
        });
        if let Some(permits) = &self.permits {
            permits.recv().unwrap_or(WindowDecodeOutcome::Decoded)
        } else {
            WindowDecodeOutcome::Decoded
        }
    }
}

impl Drop for TrackingDecoder {
    fn drop(&mut self) {
        if let Some(tx) = self.on_drop.take() {
            let _ = tx.send(self.stream_id);
        }
    }
}

fn acquire_surface(
    tracker: &Arc<SurfaceTracker>,
    reg: &Arc<Mutex<Registry>>,
    id: u64,
) -> WindowSurface {
    let weak_reg = Arc::downgrade(reg);
    WindowSurface::Tracked(tracker.acquire_with_drop_hook(id, move |sid| {
        if let Some(reg) = weak_reg.upgrade() {
            assert!(
                reg.try_lock().is_ok(),
                "surface {sid} was dropped while holding the registry lock"
            );
        }
    }))
}

fn recv_rendered(rx: &mpsc::Receiver<RenderedFrame>) -> RenderedFrame {
    rx.recv_timeout(TEST_TIMEOUT)
        .expect("timed out waiting for rendered frame")
}

#[test]
fn spawn_failure_leaves_no_binding_or_signals_and_releases_surface_outside_locks() {
    let (rendered_tx, rendered_rx) = mpsc::channel();
    let spawn_calls = Arc::new(AtomicUsize::new(0));
    let spawn_calls_ref = Arc::clone(&spawn_calls);

    let reg = Arc::new(Mutex::new(Registry::with_spawner(
        Arc::new(move |stream_id, res: &StreamResources| {
            Box::new(TrackingDecoder {
                stream_id,
                surface: Arc::clone(&res.surface),
                rendered: rendered_tx.clone(),
                permits: None,
                on_drop: None,
            })
        }),
        Arc::new(move |name, task| {
            if spawn_calls_ref.fetch_add(1, Ordering::AcqRel) == 0 {
                return Err(io::Error::other("injected worker spawn failure"));
            }
            spawn_worker_thread(name, task)
        }),
    )));
    let tracker = SurfaceTracker::new();

    let first =
        dispatch_window_surface_attach(&reg, 7, false, || Some(acquire_surface(&tracker, &reg, 1)));
    assert_eq!(
        first,
        WindowSurfaceAttachDispatch::Attached(AttachOutcome::SpawnFailed)
    );
    assert_eq!(spawn_calls.load(Ordering::Acquire), 1);
    with_locked_registry(&reg, |r| {
        assert!(r.streams.is_empty(), "failed spawn must not install stream");
        assert!(
            r.reservations.is_empty(),
            "failed spawn must clear reservation"
        );
        assert_eq!(r.drain(), (vec![], vec![]));
    });
    assert_eq!(tracker.acquired(), 1);
    assert_eq!(tracker.released(), 1);
    assert_eq!(tracker.released_ids(), vec![1]);

    // Frames arriving while unbound still record last_seq without creating a worker or signals.
    with_locked_registry(&reg, |r| {
        r.deliver(frame(7, 0, false));
        assert!(r.streams.is_empty());
        assert_eq!(r.drain(), (vec![], vec![]));
    });

    // Next explicit bind succeeds with exactly one live worker.
    let second =
        dispatch_window_surface_attach(&reg, 7, false, || Some(acquire_surface(&tracker, &reg, 2)));
    assert_eq!(
        second,
        WindowSurfaceAttachDispatch::Attached(AttachOutcome::Bound)
    );
    assert_eq!(spawn_calls.load(Ordering::Acquire), 2);
    with_locked_registry(&reg, |r| {
        assert_eq!(r.streams.len(), 1);
        assert!(r.streams[&7].worker.is_some());
        assert!(r.reservations.is_empty());
    });

    with_locked_registry(&reg, |r| {
        r.deliver(frame(7, 1, true));
        r.deliver(frame(7, 2, false));
    });
    assert_eq!(
        recv_rendered(&rendered_rx),
        RenderedFrame {
            stream_id: 7,
            seq: 1,
            surface: Some((2, 1)),
        }
    );
    assert_eq!(
        recv_rendered(&rendered_rx),
        RenderedFrame {
            stream_id: 7,
            seq: 2,
            surface: Some((2, 1)),
        }
    );
    assert_eq!(
        with_locked_registry(&reg, |r| r.drain()),
        (vec![], vec![(7, 1)])
    );

    let detached = dispatch_window_surface_attach(&reg, 7, true, || {
        panic!("explicit null surface must not invoke conversion")
    });
    assert_eq!(detached, WindowSurfaceAttachDispatch::Detached);
    assert_eq!(tracker.acquired(), 2);
    assert_eq!(tracker.released(), 2);
    assert_eq!(tracker.released_ids(), vec![1, 2]);
}

#[test]
fn paused_creation_keeps_other_streams_running_and_coalesces_to_latest_surface() {
    let (rendered_tx, rendered_rx) = mpsc::channel();
    let (entered7_tx, entered7_rx) = mpsc::channel();
    let (resume7_tx, resume7_rx) = mpsc::channel();
    let resume7_rx = Mutex::new(resume7_rx);
    let spawn_calls_7 = Arc::new(AtomicUsize::new(0));
    let spawn_calls_7_ref = Arc::clone(&spawn_calls_7);

    let reg = Arc::new(Mutex::new(Registry::with_spawner(
        Arc::new(move |stream_id, res: &StreamResources| {
            Box::new(TrackingDecoder {
                stream_id,
                surface: Arc::clone(&res.surface),
                rendered: rendered_tx.clone(),
                permits: None,
                on_drop: None,
            })
        }),
        Arc::new(move |name, task| {
            if name == "rc-win-dec-7" {
                spawn_calls_7_ref.fetch_add(1, Ordering::AcqRel);
                entered7_tx.send(()).unwrap();
                resume7_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(TEST_TIMEOUT)
                    .expect("timed out waiting to resume stream 7 spawn");
            }
            spawn_worker_thread(name, task)
        }),
    )));
    let tracker = SurfaceTracker::new();

    // Stream 8 is already active before stream 7 starts creating.
    assert_eq!(
        attach_window_in(&reg, 8, acquire_surface(&tracker, &reg, 80)),
        AttachOutcome::Bound
    );
    assert_eq!(with_locked_registry(&reg, |r| r.drain()), (vec![8], vec![]));

    let reg_bg = Arc::clone(&reg);
    let tracker_bg = Arc::clone(&tracker);
    let creator = std::thread::spawn(move || {
        attach_window_in(&reg_bg, 7, acquire_surface(&tracker_bg, &reg_bg, 1))
    });
    entered7_rx
        .recv_timeout(TEST_TIMEOUT)
        .expect("stream 7 did not enter spawn");

    // While stream 7 is paused in creation, stream 8 keeps delivering and polling unobstructed.
    with_locked_registry(&reg, |r| {
        r.deliver(frame(8, 10, true));
        r.deliver(frame(8, 11, false));
    });
    assert_eq!(
        recv_rendered(&rendered_rx),
        RenderedFrame {
            stream_id: 8,
            seq: 10,
            surface: Some((80, 1)),
        }
    );
    assert_eq!(
        recv_rendered(&rendered_rx),
        RenderedFrame {
            stream_id: 8,
            seq: 11,
            surface: Some((80, 1)),
        }
    );
    assert_eq!(
        with_locked_registry(&reg, |r| r.drain()),
        (vec![], vec![(8, 10)])
    );

    // Reserved stream 7 accepts no video frames and emits no IDR request yet, but still tracks last_seq.
    with_locked_registry(&reg, |r| {
        r.deliver(frame(7, 4, false));
        assert!(!r.streams.contains_key(&7));
        assert!(r.reservations.contains_key(&7));
        assert_eq!(r.drain(), (vec![], vec![]));
    });
    assert!(rendered_rx.try_recv().is_err());

    // Rapid surface updates coalesce into the same reservation, releasing superseded refs outside lock.
    assert_eq!(
        attach_window_in(&reg, 7, acquire_surface(&tracker, &reg, 2)),
        AttachOutcome::CoalescedIntoPending
    );
    assert_eq!(tracker.released_ids(), vec![1]);
    assert_eq!(
        attach_window_in(&reg, 7, acquire_surface(&tracker, &reg, 3)),
        AttachOutcome::CoalescedIntoPending
    );
    assert_eq!(tracker.released_ids(), vec![1, 2]);
    assert_eq!(spawn_calls_7.load(Ordering::Acquire), 1);

    resume7_tx.send(()).unwrap();
    assert_eq!(creator.join().unwrap(), AttachOutcome::Bound);
    assert_eq!(spawn_calls_7.load(Ordering::Acquire), 1);
    with_locked_registry(&reg, |r| {
        assert_eq!(r.streams.len(), 2);
        assert!(r.reservations.is_empty());
    });

    // Only Surface 3 is handed to the worker; IDR 4 does not satisfy Some(4) while IDR 5 does.
    with_locked_registry(&reg, |r| {
        r.deliver(frame(7, 4, true));
        r.deliver(frame(7, 5, true));
    });
    assert_eq!(
        recv_rendered(&rendered_rx),
        RenderedFrame {
            stream_id: 7,
            seq: 4,
            surface: Some((3, 1)),
        }
    );
    assert_eq!(
        recv_rendered(&rendered_rx),
        RenderedFrame {
            stream_id: 7,
            seq: 5,
            surface: Some((3, 1)),
        }
    );
    // Two pending frames are the capacity. Wait for decoder admission before sending P6.
    with_locked_registry(&reg, |r| r.deliver(frame(7, 6, false)));
    assert_eq!(
        recv_rendered(&rendered_rx),
        RenderedFrame {
            stream_id: 7,
            seq: 6,
            surface: Some((3, 1)),
        }
    );
    assert_eq!(
        with_locked_registry(&reg, |r| r.drain()),
        (vec![], vec![(7, 4), (7, 5)])
    );

    with_locked_registry(&reg, Registry::reset);
    assert_eq!(tracker.acquired(), 4);
    assert_eq!(tracker.released(), 4);
}

#[test]
fn coalesced_pending_surface_is_released_when_spawn_fails() {
    let (rendered_tx, _rendered_rx) = mpsc::channel();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let resume_rx = Mutex::new(resume_rx);

    let reg = Arc::new(Mutex::new(Registry::with_spawner(
        Arc::new(move |stream_id, res: &StreamResources| {
            Box::new(TrackingDecoder {
                stream_id,
                surface: Arc::clone(&res.surface),
                rendered: rendered_tx.clone(),
                permits: None,
                on_drop: None,
            })
        }),
        Arc::new(move |_name, _task| {
            entered_tx.send(()).unwrap();
            resume_rx
                .lock()
                .unwrap()
                .recv_timeout(TEST_TIMEOUT)
                .unwrap();
            Err(io::Error::other("injected failure after coalesce"))
        }),
    )));
    let tracker = SurfaceTracker::new();

    let reg_bg = Arc::clone(&reg);
    let tracker_bg = Arc::clone(&tracker);
    let creator = std::thread::spawn(move || {
        attach_window_in(&reg_bg, 7, acquire_surface(&tracker_bg, &reg_bg, 1))
    });
    entered_rx.recv_timeout(TEST_TIMEOUT).unwrap();

    assert_eq!(
        attach_window_in(&reg, 7, acquire_surface(&tracker, &reg, 2)),
        AttachOutcome::CoalescedIntoPending
    );
    assert_eq!(tracker.released_ids(), vec![1]);

    resume_tx.send(()).unwrap();
    assert_eq!(creator.join().unwrap(), AttachOutcome::SpawnFailed);

    with_locked_registry(&reg, |r| {
        assert!(r.streams.is_empty());
        assert!(r.reservations.is_empty());
        assert_eq!(r.drain(), (vec![], vec![]));
    });
    assert_eq!(tracker.acquired(), 2);
    assert_eq!(tracker.released(), 2);
    assert_eq!(tracker.released_ids(), vec![1, 2]);
}

#[test]
fn unbind_during_creation_invalidates_late_success_without_resurrecting() {
    let (rendered_tx, _rendered_rx) = mpsc::channel();
    let (dropped_tx, dropped_rx) = mpsc::channel();
    let (spawned_tx, spawned_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let resume_rx = Mutex::new(resume_rx);

    let reg = Arc::new(Mutex::new(Registry::with_spawner(
        Arc::new(move |stream_id, res: &StreamResources| {
            Box::new(TrackingDecoder {
                stream_id,
                surface: Arc::clone(&res.surface),
                rendered: rendered_tx.clone(),
                permits: None,
                on_drop: Some(dropped_tx.clone()),
            })
        }),
        Arc::new(move |name, task| {
            let handle = spawn_worker_thread(name, task)?;
            spawned_tx.send(()).unwrap();
            resume_rx
                .lock()
                .unwrap()
                .recv_timeout(TEST_TIMEOUT)
                .unwrap();
            Ok(handle)
        }),
    )));
    let tracker = SurfaceTracker::new();

    let reg_bg = Arc::clone(&reg);
    let tracker_bg = Arc::clone(&tracker);
    let creator = std::thread::spawn(move || {
        attach_window_in(&reg_bg, 7, acquire_surface(&tracker_bg, &reg_bg, 1))
    });
    spawned_rx.recv_timeout(TEST_TIMEOUT).unwrap();

    detach_window_in(&reg, 7);
    assert_eq!(tracker.released(), 1);
    assert_eq!(tracker.released_ids(), vec![1]);

    resume_tx.send(()).unwrap();
    assert_eq!(creator.join().unwrap(), AttachOutcome::Invalidated);
    assert_eq!(dropped_rx.recv_timeout(TEST_TIMEOUT).unwrap(), 7);

    with_locked_registry(&reg, |r| {
        assert!(r.streams.is_empty());
        assert!(r.reservations.is_empty());
        assert_eq!(r.drain(), (vec![], vec![]));
    });
    assert_eq!(tracker.acquired(), 1);
    assert_eq!(tracker.released(), 1);
}

#[test]
fn reset_during_creation_invalidates_late_success_even_if_rebound() {
    let (rendered_tx, rendered_rx) = mpsc::channel();
    let (dropped_tx, dropped_rx) = mpsc::channel();
    let (spawned1_tx, spawned1_rx) = mpsc::channel();
    let (resume1_tx, resume1_rx) = mpsc::channel();
    let resume1_rx = Mutex::new(resume1_rx);
    let spawn_index = AtomicUsize::new(0);

    let reg = Arc::new(Mutex::new(Registry::with_spawner(
        Arc::new(move |stream_id, res: &StreamResources| {
            Box::new(TrackingDecoder {
                stream_id,
                surface: Arc::clone(&res.surface),
                rendered: rendered_tx.clone(),
                permits: None,
                on_drop: Some(dropped_tx.clone()),
            })
        }),
        Arc::new(move |name, task| {
            let idx = spawn_index.fetch_add(1, Ordering::AcqRel);
            let handle = spawn_worker_thread(name, task)?;
            if idx == 0 {
                spawned1_tx.send(()).unwrap();
                resume1_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(TEST_TIMEOUT)
                    .unwrap();
            }
            Ok(handle)
        }),
    )));
    let tracker = SurfaceTracker::new();

    let reg_bg = Arc::clone(&reg);
    let tracker_bg = Arc::clone(&tracker);
    let stale_creator = std::thread::spawn(move || {
        attach_window_in(&reg_bg, 7, acquire_surface(&tracker_bg, &reg_bg, 1))
    });
    spawned1_rx.recv_timeout(TEST_TIMEOUT).unwrap();

    // Session reset invalidates the in-flight creation and releases Surface 1; then a fresh bind succeeds.
    with_locked_registry(&reg, Registry::reset);
    assert_eq!(tracker.released_ids(), vec![1]);
    assert_eq!(
        attach_window_in(&reg, 7, acquire_surface(&tracker, &reg, 2)),
        AttachOutcome::Bound
    );

    // Releasing the stale creator tears down worker #1 without disturbing worker #2 or its signals.
    resume1_tx.send(()).unwrap();
    assert_eq!(stale_creator.join().unwrap(), AttachOutcome::Invalidated);
    assert_eq!(dropped_rx.recv_timeout(TEST_TIMEOUT).unwrap(), 7);

    with_locked_registry(&reg, |r| {
        assert_eq!(r.pending.lock().unwrap().requested_streams(), vec![7]);
        r.deliver(frame(7, 0, true));
        r.deliver(frame(7, 1, false));
    });
    assert_eq!(
        recv_rendered(&rendered_rx),
        RenderedFrame {
            stream_id: 7,
            seq: 0,
            surface: Some((2, 1)),
        }
    );
    assert_eq!(
        recv_rendered(&rendered_rx),
        RenderedFrame {
            stream_id: 7,
            seq: 1,
            surface: Some((2, 1)),
        }
    );
    assert_eq!(
        with_locked_registry(&reg, |r| r.drain()),
        (vec![], vec![(7, 0)])
    );

    with_locked_registry(&reg, Registry::reset);
    assert_eq!(dropped_rx.recv_timeout(TEST_TIMEOUT).unwrap(), 7);
    assert_eq!(tracker.acquired(), 2);
    assert_eq!(tracker.released(), 2);
}

#[test]
fn late_spawn_failure_does_not_delete_newer_reservation() {
    let (rendered_tx, rendered_rx) = mpsc::channel();
    let (entered1_tx, entered1_rx) = mpsc::channel();
    let (resume1_tx, resume1_rx) = mpsc::channel();
    let (entered2_tx, entered2_rx) = mpsc::channel();
    let (resume2_tx, resume2_rx) = mpsc::channel();
    let resume1_rx = Mutex::new(resume1_rx);
    let resume2_rx = Mutex::new(resume2_rx);
    let call_index = AtomicUsize::new(0);

    let reg = Arc::new(Mutex::new(Registry::with_spawner(
        Arc::new(move |stream_id, res: &StreamResources| {
            Box::new(TrackingDecoder {
                stream_id,
                surface: Arc::clone(&res.surface),
                rendered: rendered_tx.clone(),
                permits: None,
                on_drop: None,
            })
        }),
        Arc::new(
            move |name, task| match call_index.fetch_add(1, Ordering::AcqRel) {
                0 => {
                    entered1_tx.send(()).unwrap();
                    resume1_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(TEST_TIMEOUT)
                        .unwrap();
                    Err(io::Error::other("late spawn failure"))
                }
                _ => {
                    entered2_tx.send(()).unwrap();
                    resume2_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(TEST_TIMEOUT)
                        .unwrap();
                    spawn_worker_thread(name, task)
                }
            },
        ),
    )));
    let tracker = SurfaceTracker::new();

    let reg1 = Arc::clone(&reg);
    let tracker1 = Arc::clone(&tracker);
    let first_creator = std::thread::spawn(move || {
        attach_window_in(&reg1, 7, acquire_surface(&tracker1, &reg1, 1))
    });
    entered1_rx.recv_timeout(TEST_TIMEOUT).unwrap();

    // Unbind reservation #1 and immediately start reservation #2.
    detach_window_in(&reg, 7);
    assert_eq!(tracker.released_ids(), vec![1]);

    let reg2 = Arc::clone(&reg);
    let tracker2 = Arc::clone(&tracker);
    let second_creator = std::thread::spawn(move || {
        attach_window_in(&reg2, 7, acquire_surface(&tracker2, &reg2, 2))
    });
    entered2_rx.recv_timeout(TEST_TIMEOUT).unwrap();

    // Reservation #1 fails late: it must not remove reservation #2 or drop Surface 2.
    resume1_tx.send(()).unwrap();
    assert_eq!(first_creator.join().unwrap(), AttachOutcome::Invalidated);
    with_locked_registry(&reg, |r| {
        assert!(r.reservations.contains_key(&7));
        assert!(r.streams.is_empty());
    });
    assert_eq!(tracker.released(), 1);

    // Reservation #2 finishes normally and binds Surface 2.
    resume2_tx.send(()).unwrap();
    assert_eq!(second_creator.join().unwrap(), AttachOutcome::Bound);
    with_locked_registry(&reg, |r| {
        r.deliver(frame(7, 0, true));
        r.deliver(frame(7, 1, false));
    });
    assert_eq!(
        recv_rendered(&rendered_rx),
        RenderedFrame {
            stream_id: 7,
            seq: 0,
            surface: Some((2, 1)),
        }
    );
    assert_eq!(
        recv_rendered(&rendered_rx),
        RenderedFrame {
            stream_id: 7,
            seq: 1,
            surface: Some((2, 1)),
        }
    );

    with_locked_registry(&reg, Registry::reset);
    assert_eq!(tracker.acquired(), 2);
    assert_eq!(tracker.released(), 2);
}

#[test]
fn hot_surface_replace_reuses_worker_and_tracks_display_surface_during_decode() {
    let (rendered_tx, rendered_rx) = mpsc::channel();
    let (permit_tx, permit_rx) = mpsc::channel();
    let permit_rx = Mutex::new(Some(permit_rx));
    let captured_slot: Arc<Mutex<Option<Arc<WindowSurfaceSlot>>>> = Arc::new(Mutex::new(None));
    let captured_slot_ref = Arc::clone(&captured_slot);
    let spawn_calls = Arc::new(AtomicUsize::new(0));
    let spawn_calls_ref = Arc::clone(&spawn_calls);

    let reg = Arc::new(Mutex::new(Registry::with_spawner(
        Arc::new(move |stream_id, res: &StreamResources| {
            *captured_slot_ref.lock().unwrap() = Some(Arc::clone(&res.surface));
            Box::new(TrackingDecoder {
                stream_id,
                surface: Arc::clone(&res.surface),
                rendered: rendered_tx.clone(),
                permits: Some(
                    permit_rx
                        .lock()
                        .unwrap()
                        .take()
                        .expect("only one worker must be spawned"),
                ),
                on_drop: None,
            })
        }),
        Arc::new(move |name, task| {
            spawn_calls_ref.fetch_add(1, Ordering::AcqRel);
            spawn_worker_thread(name, task)
        }),
    )));
    let tracker = SurfaceTracker::new();

    assert_eq!(
        attach_window_in(&reg, 7, acquire_surface(&tracker, &reg, 1)),
        AttachOutcome::Bound
    );
    assert_eq!(spawn_calls.load(Ordering::Acquire), 1);
    assert_eq!(with_locked_registry(&reg, |r| r.drain()), (vec![7], vec![]));

    // Park the worker mid-decode on IDR 1 while bound to Surface 1.
    with_locked_registry(&reg, |r| r.deliver(frame(7, 1, true)));
    assert_eq!(
        recv_rendered(&rendered_rx),
        RenderedFrame {
            stream_id: 7,
            seq: 1,
            surface: Some((1, 1)),
        }
    );

    // Replace Surface 1 with Surface 2 mid-decode; check both registry and surface slot locks are
    // free when Surface 2 is later released on detach.
    let slot = captured_slot.lock().unwrap().clone().unwrap();
    let weak_reg = Arc::downgrade(&reg);
    let weak_slot = Arc::downgrade(&slot);
    let surface2 = WindowSurface::Tracked(tracker.acquire_with_drop_hook(2, move |sid| {
        if let Some(reg) = weak_reg.upgrade() {
            assert!(
                reg.try_lock().is_ok(),
                "surface {sid} dropped while holding registry lock"
            );
        }
        if let Some(slot) = weak_slot.upgrade() {
            assert!(
                slot.try_lock_available(),
                "surface {sid} dropped while holding surface slot lock"
            );
        }
    }));

    assert_eq!(attach_window_in(&reg, 7, surface2), AttachOutcome::Bound);
    assert_eq!(
        spawn_calls.load(Ordering::Acquire),
        1,
        "hot surface swap must reuse existing worker"
    );
    assert_eq!(tracker.released_ids(), vec![1]);

    // Finish IDR 1, then feed IDR 2 + P 3 and verify actual display switched to Surface 2 (gen 2).
    permit_tx.send(WindowDecodeOutcome::Decoded).unwrap();
    with_locked_registry(&reg, |r| {
        r.deliver(frame(7, 2, true));
        r.deliver(frame(7, 3, false));
    });
    assert_eq!(
        recv_rendered(&rendered_rx),
        RenderedFrame {
            stream_id: 7,
            seq: 2,
            surface: Some((2, 2)),
        }
    );
    permit_tx.send(WindowDecodeOutcome::Decoded).unwrap();
    assert_eq!(
        recv_rendered(&rendered_rx),
        RenderedFrame {
            stream_id: 7,
            seq: 3,
            surface: Some((2, 2)),
        }
    );
    assert_eq!(
        with_locked_registry(&reg, |r| r.drain()),
        (vec![], vec![(7, 1), (7, 2)])
    );

    detach_window_in(&reg, 7);
    drop(permit_tx);
    assert_eq!(tracker.acquired(), 2);
    assert_eq!(tracker.released(), 2);
    assert_eq!(tracker.released_ids(), vec![1, 2]);
}

#[test]
fn late_result_from_unbound_worker_does_not_corrupt_rebound_stream_display_or_signals() {
    let (rendered1_tx, rendered1_rx) = mpsc::channel();
    let (permits1_tx, permits1_rx) = mpsc::channel();
    let (dropped1_tx, dropped1_rx) = mpsc::channel();
    let (rendered2_tx, rendered2_rx) = mpsc::channel();
    let (permits2_tx, permits2_rx) = mpsc::channel();
    let (dropped2_tx, dropped2_rx) = mpsc::channel();

    let setups = Mutex::new(VecDeque::from([
        (rendered1_tx, permits1_rx, dropped1_tx),
        (rendered2_tx, permits2_rx, dropped2_tx),
    ]));

    let reg = Arc::new(Mutex::new(Registry::new(Arc::new(
        move |stream_id, res: &StreamResources| {
            let (rendered, permits, on_drop) = setups
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected third worker");
            Box::new(TrackingDecoder {
                stream_id,
                surface: Arc::clone(&res.surface),
                rendered,
                permits: Some(permits),
                on_drop: Some(on_drop),
            })
        },
    ))));
    let tracker = SurfaceTracker::new();

    assert_eq!(
        attach_window_in(&reg, 7, acquire_surface(&tracker, &reg, 1)),
        AttachOutcome::Bound
    );
    with_locked_registry(&reg, |r| r.deliver(frame(7, 1, true)));
    assert_eq!(
        recv_rendered(&rendered1_rx),
        RenderedFrame {
            stream_id: 7,
            seq: 1,
            surface: Some((1, 1)),
        }
    );

    // Unbind while worker #1 is decoding IDR 1, then immediately rebind onto Surface 2.
    detach_window_in(&reg, 7);
    assert_eq!(tracker.released_ids(), vec![1]);
    assert_eq!(
        attach_window_in(&reg, 7, acquire_surface(&tracker, &reg, 2)),
        AttachOutcome::Bound
    );

    // Deliver IDR 2 to worker #2 and park it mid-decode.
    with_locked_registry(&reg, |r| r.deliver(frame(7, 2, true)));
    assert_eq!(
        recv_rendered(&rendered2_rx),
        RenderedFrame {
            stream_id: 7,
            seq: 2,
            surface: Some((2, 1)),
        }
    );

    // Retired worker #1 finishes late with NeedKeyframe: it must neither publish signals nor wipe
    // worker #2's in-flight IDR 2 candidate.
    permits1_tx.send(WindowDecodeOutcome::NeedKeyframe).unwrap();
    drop(permits1_tx);
    assert_eq!(dropped1_rx.recv_timeout(TEST_TIMEOUT).unwrap(), 7);
    assert_eq!(with_locked_registry(&reg, |r| r.drain()), (vec![], vec![]));

    // Worker #2 completes IDR 2 and decodes P 3 onto Surface 2.
    with_locked_registry(&reg, |r| r.deliver(frame(7, 3, false)));
    permits2_tx.send(WindowDecodeOutcome::Decoded).unwrap();
    assert_eq!(
        recv_rendered(&rendered2_rx),
        RenderedFrame {
            stream_id: 7,
            seq: 3,
            surface: Some((2, 1)),
        }
    );
    assert_eq!(
        with_locked_registry(&reg, |r| r.drain()),
        (vec![], vec![(7, 2)])
    );

    detach_window_in(&reg, 7);
    drop(permits2_tx);
    assert_eq!(dropped2_rx.recv_timeout(TEST_TIMEOUT).unwrap(), 7);
    assert_eq!(tracker.acquired(), 2);
    assert_eq!(tracker.released(), 2);
}

#[test]
fn non_null_surface_conversion_failure_keeps_existing_binding_and_invalid_stream_ignored() {
    let (rendered_tx, rendered_rx) = mpsc::channel();
    let reg = Arc::new(Mutex::new(Registry::new(Arc::new(
        move |stream_id, res: &StreamResources| {
            Box::new(TrackingDecoder {
                stream_id,
                surface: Arc::clone(&res.surface),
                rendered: rendered_tx.clone(),
                permits: None,
                on_drop: None,
            })
        },
    ))));
    let tracker = SurfaceTracker::new();

    assert_eq!(
        dispatch_window_surface_attach(&reg, 7, false, || {
            Some(acquire_surface(&tracker, &reg, 1))
        }),
        WindowSurfaceAttachDispatch::Attached(AttachOutcome::Bound)
    );

    // Non-null Surface whose native conversion returns None must preserve the active binding.
    assert_eq!(
        dispatch_window_surface_attach(&reg, 7, false, || None),
        WindowSurfaceAttachDispatch::ConvertFailedKeptExisting
    );
    assert_eq!(tracker.released(), 0);
    with_locked_registry(&reg, |r| {
        assert!(r.streams.contains_key(&7));
        r.deliver(frame(7, 1, true));
    });
    assert_eq!(
        recv_rendered(&rendered_rx),
        RenderedFrame {
            stream_id: 7,
            seq: 1,
            surface: Some((1, 1)),
        }
    );

    // Invalid stream IDs are ignored without invoking conversion or altering stream 7.
    let mut convert_calls = 0usize;
    for bad_id in [i32::MIN, -1, 0, 256, i32::MAX] {
        assert_eq!(
            dispatch_window_surface_attach(&reg, bad_id, false, || {
                convert_calls += 1;
                None
            }),
            WindowSurfaceAttachDispatch::IgnoredInvalidStream
        );
        assert_eq!(
            dispatch_window_surface_attach(&reg, bad_id, true, || {
                convert_calls += 1;
                None
            }),
            WindowSurfaceAttachDispatch::IgnoredInvalidStream
        );
    }
    assert_eq!(convert_calls, 0);
    assert_eq!(tracker.released(), 0);

    // Only an explicit null Surface detaches stream 7.
    assert_eq!(
        dispatch_window_surface_attach(&reg, 7, true, || {
            convert_calls += 1;
            None
        }),
        WindowSurfaceAttachDispatch::Detached
    );
    assert_eq!(convert_calls, 0);
    with_locked_registry(&reg, |r| assert!(r.streams.is_empty()));
    assert_eq!(tracker.acquired(), 1);
    assert_eq!(tracker.released(), 1);
}

#[test]
fn spawn_failure_diagnostic_logging_is_rate_limited_and_has_fixed_reason() {
    assert_eq!(
        format_spawn_failure_event(7),
        "window_media event=worker_spawn_failed stream_id=7 reason=thread_spawn_failed"
    );

    let slot = AtomicU64::new(LOG_THROTTLE_UNSET);
    let mut emitted = Vec::new();
    let mut msg_calls = 0usize;

    assert!(!try_emit_throttled_with(
        false,
        &slot,
        0,
        || {
            msg_calls += 1;
            format_spawn_failure_event(7)
        },
        |m| emitted.push(m.to_string()),
    ));
    assert_eq!(msg_calls, 0);
    assert!(emitted.is_empty());

    assert!(try_emit_throttled_with(
        true,
        &slot,
        0,
        || {
            msg_calls += 1;
            format_spawn_failure_event(7)
        },
        |m| emitted.push(m.to_string()),
    ));
    assert!(!try_emit_throttled_with(
        true,
        &slot,
        WINDOW_MEDIA_LOG_COOLDOWN_MS - 1,
        || {
            msg_calls += 1;
            format_spawn_failure_event(7)
        },
        |m| emitted.push(m.to_string()),
    ));
    assert!(try_emit_throttled_with(
        true,
        &slot,
        WINDOW_MEDIA_LOG_COOLDOWN_MS,
        || {
            msg_calls += 1;
            format_spawn_failure_event(9)
        },
        |m| emitted.push(m.to_string()),
    ));

    assert_eq!(msg_calls, 2);
    assert_eq!(
        emitted,
        vec![
            "window_media event=worker_spawn_failed stream_id=7 reason=thread_spawn_failed",
            "window_media event=worker_spawn_failed stream_id=9 reason=thread_spawn_failed",
        ]
    );
}

#[test]
fn entry_test_helper_compat_and_try_entry_failure_leaves_streams_empty() {
    let (rendered_tx, _rendered_rx) = mpsc::channel();
    let tx_fail = rendered_tx.clone();
    let mut failing_reg = Registry::with_spawner(
        Arc::new(move |stream_id, res: &StreamResources| {
            Box::new(TrackingDecoder {
                stream_id,
                surface: Arc::clone(&res.surface),
                rendered: tx_fail.clone(),
                permits: None,
                on_drop: None,
            })
        }),
        Arc::new(|_, _| Err(io::Error::other("injected failure"))),
    );
    assert!(failing_reg.try_entry(7).is_err());
    assert!(failing_reg.streams.is_empty());
    assert_eq!(failing_reg.drain(), (vec![], vec![]));

    let mut reg = Registry::new(Arc::new(move |stream_id, res: &StreamResources| {
        Box::new(TrackingDecoder {
            stream_id,
            surface: Arc::clone(&res.surface),
            rendered: rendered_tx.clone(),
            permits: None,
            on_drop: None,
        })
    }));
    reg.entry(7);
    assert_eq!(reg.streams.len(), 1);
    assert!(reg.streams[&7].worker.is_some());
    reg.reset();
}

#[test]
fn late_surface_conversion_cannot_undo_unbind_reset_or_newer_conversion() {
    for action in ["unbind", "reset", "replace"] {
        let (rendered_tx, rendered_rx) = mpsc::channel();
        let reg = Arc::new(Mutex::new(Registry::new(Arc::new(
            move |stream_id, res| {
                Box::new(TrackingDecoder {
                    stream_id,
                    surface: Arc::clone(&res.surface),
                    rendered: rendered_tx.clone(),
                    permits: None,
                    on_drop: None,
                })
            },
        ))));
        let tracker = SurfaceTracker::new();
        let outcome = dispatch_window_surface_attach(&reg, 7, false, || {
            // Interleave another JNI call while the first conversion has no native
            // window yet. The converter itself must not hold the registry lock.
            assert!(reg.try_lock().is_ok());
            match action {
                "unbind" => {
                    detach_window_in(&reg, 7);
                }
                "reset" => with_locked_registry(&reg, Registry::reset),
                _ => assert_eq!(
                    dispatch_window_surface_attach(&reg, 7, false, || {
                        Some(acquire_surface(&tracker, &reg, 2))
                    }),
                    WindowSurfaceAttachDispatch::Attached(AttachOutcome::Bound)
                ),
            }
            Some(acquire_surface(&tracker, &reg, 1))
        });
        assert_eq!(
            outcome,
            WindowSurfaceAttachDispatch::Attached(AttachOutcome::Invalidated),
            "{action}"
        );
        assert_eq!(tracker.released_ids(), vec![1]);
        if action == "replace" {
            with_locked_registry(&reg, |r| r.deliver(frame(7, 0, true)));
            assert_eq!(recv_rendered(&rendered_rx).surface, Some((2, 1)));
            detach_window_in(&reg, 7);
        }
        with_locked_registry(&reg, |r| {
            assert!(r.streams.is_empty() && r.reservations.is_empty());
            assert_eq!(r.drain(), (vec![], vec![]));
        });
        assert_eq!(tracker.acquired(), tracker.released());
    }
}

#[test]
fn unwinding_creator_clears_its_own_reservation_and_reference() {
    let reg = Arc::new(Mutex::new(Registry::new(Arc::new(|_, _| {
        panic!("injected decoder creation panic")
    }))));
    let tracker = SurfaceTracker::new();
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        attach_window_in(&reg, 7, acquire_surface(&tracker, &reg, 1))
    }));
    assert!(res.is_err());
    with_locked_registry(&reg, |r| {
        assert!(r.reservations.is_empty() && r.streams.is_empty());
        assert_eq!(r.drain(), (vec![], vec![]));
    });
    assert_eq!(tracker.released_ids(), vec![1]);
}

#[test]
fn failed_worker_cannot_cancel_a_concurrent_explicit_rebind() {
    for observe_disconnect in [true, false] {
        let (rendered_tx, rendered_rx) = mpsc::channel();
        let spawns = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&spawns);
        let reg = Arc::new(Mutex::new(Registry::with_spawner(
            Arc::new(move |stream_id, res| {
                Box::new(TrackingDecoder {
                    stream_id,
                    surface: Arc::clone(&res.surface),
                    rendered: rendered_tx.clone(),
                    permits: None,
                    on_drop: None,
                })
            }),
            Arc::new(move |name, task| {
                if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                    // The first thread exits without running the decoder loop.
                    std::thread::Builder::new()
                        .name(name)
                        .spawn(move || drop(task))
                } else {
                    spawn_worker_thread(name, task)
                }
            }),
        )));
        let tracker = SurfaceTracker::new();
        assert_eq!(
            attach_window_in(&reg, 7, acquire_surface(&tracker, &reg, 1)),
            AttachOutcome::Bound
        );
        let worker = with_locked_registry(&reg, |r| {
            r.streams.get_mut(&7).unwrap().worker.take().unwrap()
        });
        worker.join().unwrap();
        let outcome = dispatch_window_surface_attach(&reg, 7, false, || {
            if observe_disconnect {
                // Delivery discovers the dead receiver while JNI is acquiring the new Surface.
                with_locked_registry(&reg, |r| {
                    r.deliver(frame(7, 1, true));
                    assert!(!r.streams.contains_key(&7));
                    assert_eq!(r.drain(), (vec![], vec![]));
                });
            }
            Some(acquire_surface(&tracker, &reg, 2))
        });
        assert_eq!(
            outcome,
            WindowSurfaceAttachDispatch::Attached(AttachOutcome::Bound)
        );
        assert_eq!(spawns.load(Ordering::Relaxed), 2);
        assert_eq!(tracker.released_ids(), vec![1]);
        with_locked_registry(&reg, |r| {
            assert_eq!(r.drain(), (vec![7], vec![]));
            assert_eq!(r.drain(), (vec![], vec![]));
            r.deliver(frame(7, 2, true));
        });
        assert_eq!(recv_rendered(&rendered_rx).surface, Some((2, 1)));
        detach_window_in(&reg, 7);
        assert_eq!(tracker.released_ids(), vec![1, 2]);
    }
}
