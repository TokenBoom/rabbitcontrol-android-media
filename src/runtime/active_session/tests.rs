use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::thread;
use std::time::Duration;

use serde_json::json;

use super::{
    cancel_window_file_drop_with_hook, close_slot, dispatch_session_command, install_session,
    peer_supports_password_verify, prepare_for_open, start_window_file_drop,
    start_window_file_drop_with_hook, CloseSlotResult, InstallOutcome, ManagedSession,
    OpenPrepOutcome, SessionSlot, NO_ACTIVE_SESSION_MSG, SESSION_SWITCHED_MSG,
};

const SAFETY_TIMEOUT: Duration = Duration::from_secs(5);
const HIGH_BIT_BLOB_ID: u64 = (1u64 << 63) + 77;

type StartHandler = Box<dyn FnOnce(u32, PathBuf) -> Result<u64, String> + Send>;
type CancelHandler = Box<dyn FnOnce(u64) -> bool + Send>;

struct FakeSessionState {
    running: AtomicBool,
    supports_password_verify: AtomicBool,
    panic_at: Mutex<Option<&'static str>>,
    lock_on_disconnect_calls: AtomicUsize,
    detach_terminals_calls: AtomicUsize,
    disconnect_calls: AtomicUsize,
    join_calls: AtomicUsize,
    start_calls: AtomicUsize,
    cancel_calls: AtomicUsize,
    cancel_blob_ids: Mutex<Vec<u64>>,
    events: Mutex<Vec<&'static str>>,
    disconnect_waiters: Mutex<Vec<mpsc::Sender<()>>>,
}

impl FakeSessionState {
    fn new() -> Self {
        Self {
            running: AtomicBool::new(true),
            supports_password_verify: AtomicBool::new(false),
            panic_at: Mutex::new(None),
            lock_on_disconnect_calls: AtomicUsize::new(0),
            detach_terminals_calls: AtomicUsize::new(0),
            disconnect_calls: AtomicUsize::new(0),
            join_calls: AtomicUsize::new(0),
            start_calls: AtomicUsize::new(0),
            cancel_calls: AtomicUsize::new(0),
            cancel_blob_ids: Mutex::new(Vec::new()),
            events: Mutex::new(Vec::new()),
            disconnect_waiters: Mutex::new(Vec::new()),
        }
    }

    fn record(&self, event: &'static str) {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(event);
        if *self.panic_at.lock().unwrap() == Some(event) {
            panic!("injected panic in {event}");
        }
    }

    fn subscribe_disconnect(&self) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::channel();
        self.disconnect_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(tx);
        rx
    }

    fn events(&self) -> Vec<&'static str> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn cancel_blob_ids(&self) -> Vec<u64> {
        self.cancel_blob_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Non-Clone test double matching `SessionHandle` ownership semantics (`join_session(self)`).
struct FakeSession {
    state: Arc<FakeSessionState>,
    start_handlers: Mutex<VecDeque<StartHandler>>,
    cancel_handlers: Mutex<VecDeque<CancelHandler>>,
}

impl FakeSession {
    fn new() -> (Self, Arc<FakeSessionState>) {
        let state = Arc::new(FakeSessionState::new());
        let handle = Self {
            state: Arc::clone(&state),
            start_handlers: Mutex::new(VecDeque::new()),
            cancel_handlers: Mutex::new(VecDeque::new()),
        };
        (handle, state)
    }

    fn push_start_handler<F>(&self, f: F)
    where
        F: FnOnce(u32, PathBuf) -> Result<u64, String> + Send + 'static,
    {
        self.start_handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(Box::new(f));
    }

    fn push_cancel_handler<F>(&self, f: F)
    where
        F: FnOnce(u64) -> bool + Send + 'static,
    {
        self.cancel_handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(Box::new(f));
    }
}

impl ManagedSession for FakeSession {
    fn is_running(&self) -> bool {
        self.state.running.load(Ordering::Acquire)
    }

    fn peer_supports_password_verify(&self) -> bool {
        self.state.supports_password_verify.load(Ordering::Acquire)
    }

    fn request_lock_on_disconnect(&self) {
        self.state
            .lock_on_disconnect_calls
            .fetch_add(1, Ordering::AcqRel);
        self.state.record("lock_remote");
    }

    fn detach_all_terminals(&self) {
        self.state
            .detach_terminals_calls
            .fetch_add(1, Ordering::AcqRel);
        self.state.record("detach_terminals");
    }

    fn send_disconnect(&self) {
        self.state.disconnect_calls.fetch_add(1, Ordering::AcqRel);
        self.state.record("disconnect");
        let waiters = {
            let mut list = self
                .state
                .disconnect_waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *list)
        };
        for tx in waiters {
            let _ = tx.send(());
        }
    }

    fn join_session(self) {
        self.state.join_calls.fetch_add(1, Ordering::AcqRel);
        self.state.running.store(false, Ordering::Release);
        self.state.record("join");
    }

    fn start_window_file_drop(
        &self,
        window_id: u32,
        _x: i32,
        _y: i32,
        source_path: PathBuf,
        _override_filename: Option<String>,
    ) -> Result<u64, String> {
        self.state.start_calls.fetch_add(1, Ordering::AcqRel);
        let handler = self
            .start_handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front();
        match handler {
            Some(f) => f(window_id, source_path),
            None => Ok(1),
        }
    }

    fn cancel_window_file_drop(&self, blob_id: u64) -> bool {
        self.state.cancel_calls.fetch_add(1, Ordering::AcqRel);
        self.state
            .cancel_blob_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(blob_id);
        let handler = self
            .cancel_handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front();
        match handler {
            Some(f) => f(blob_id),
            None => true,
        }
    }
}

fn disconnect(
    slot: &RwLock<SessionSlot<FakeSession>>,
    lock_remote: bool,
    budget: Duration,
    on_detach: impl FnOnce(),
) -> CloseSlotResult {
    let target = slot.read().unwrap().disconnect_target();
    close_slot(slot, target, lock_remote, budget, on_detach)
}

fn install_fake(
    slot: &RwLock<SessionSlot<FakeSession>>,
    epoch: &AtomicU64,
    expected_epoch: u64,
    session: FakeSession,
) {
    let outcome = install_session(
        slot,
        epoch,
        expected_epoch,
        session,
        SAFETY_TIMEOUT,
        || {},
        |_| {},
    );
    assert_eq!(outcome, InstallOutcome::Installed);
}

#[test]
fn d1_start_window_file_drop_allows_write_lock_and_disconnect_before_reply() {
    let slot = Arc::new(RwLock::new(SessionSlot::<FakeSession>::default()));
    let epoch = AtomicU64::new(1);
    let (session, state) = FakeSession::new();
    let disconnect_rx = state.subscribe_disconnect();

    let (entered_tx, entered_rx) = mpsc::channel();
    let (saw_disconnect_tx, saw_disconnect_rx) = mpsc::channel();
    session.push_start_handler(move |window_id, source_path| {
        assert_eq!(window_id, 7);
        assert_eq!(source_path, PathBuf::from("drop-sample.bin"));
        entered_tx.send(()).unwrap();
        // Simulate window_drop_worker stopping only once Disconnect tears down the session.
        disconnect_rx
            .recv_timeout(SAFETY_TIMEOUT)
            .expect("disconnect must arrive before file reply is released");
        saw_disconnect_tx.send(()).unwrap();
        Err("session disconnected".to_string())
    });
    install_fake(&slot, &epoch, 1, session);

    let slot_bg = Arc::clone(&slot);
    let worker = thread::spawn(move || {
        start_window_file_drop(&slot_bg, 7, 10, 20, PathBuf::from("drop-sample.bin"), None)
    });

    entered_rx
        .recv_timeout(SAFETY_TIMEOUT)
        .expect("start_window_file_drop must enter handler");

    // Global session write lock must be immediately obtainable while file wait is parked.
    {
        let write_guard = slot
            .try_write()
            .expect("session write lock must not be blocked by in-flight start_window_file_drop");
        assert!(write_guard.active_handle().is_some());
    }

    let close_res = disconnect(&slot, false, SAFETY_TIMEOUT, || {});
    assert_eq!(close_res, CloseSlotResult::Closed);
    saw_disconnect_rx
        .recv_timeout(SAFETY_TIMEOUT)
        .expect("handler must observe disconnect");

    let start_res = worker.join().expect("worker thread must not panic");
    assert_eq!(start_res, Err(SESSION_SWITCHED_MSG.to_string()));
    assert_eq!(state.disconnect_calls.load(Ordering::Acquire), 1);
    assert_eq!(state.detach_terminals_calls.load(Ordering::Acquire), 1);
    assert_eq!(state.join_calls.load(Ordering::Acquire), 1);
    assert!(slot.read().unwrap().active_handle().is_none());
}

#[test]
fn d2_cancel_window_file_drop_branches_before_read_lock_in_enqueue_and_reply_phases() {
    for phase in ["enqueue", "reply"] {
        let slot = Arc::new(RwLock::new(SessionSlot::<FakeSession>::default()));
        let epoch = AtomicU64::new(1);
        let (session, state) = FakeSession::new();
        let disconnect_rx = state.subscribe_disconnect();

        let (entered_tx, entered_rx) = mpsc::channel();
        let (saw_disconnect_tx, saw_disconnect_rx) = mpsc::channel();
        let (admit_tx, admit_rx) = mpsc::channel();
        session.push_cancel_handler(move |blob_id| {
            assert_eq!(blob_id, HIGH_BIT_BLOB_ID);
            entered_tx.send("enqueue").unwrap();
            if phase == "reply" {
                admit_rx.recv_timeout(SAFETY_TIMEOUT).unwrap();
                entered_tx.send("reply").unwrap();
            }
            disconnect_rx
                .recv_timeout(SAFETY_TIMEOUT)
                .expect("disconnect must arrive while cancel is parked");
            saw_disconnect_tx.send(()).unwrap();
            false
        });
        install_fake(&slot, &epoch, 1, session);

        let slot_bg = Arc::clone(&slot);
        let mut cmd = json!({
            "type": "window_cancel_file_drop",
            "blobId": HIGH_BIT_BLOB_ID,
        });
        let worker = thread::spawn(move || {
            dispatch_session_command(&slot_bg, &mut cmd, |_g, _kind, _cmd| {
                panic!("window_cancel_file_drop must branch before general session read lock")
            })
        });

        assert_eq!(entered_rx.recv_timeout(SAFETY_TIMEOUT).unwrap(), "enqueue");
        if phase == "reply" {
            admit_tx.send(()).unwrap();
            assert_eq!(entered_rx.recv_timeout(SAFETY_TIMEOUT).unwrap(), "reply");
        }
        {
            let write_guard = slot
                .try_write()
                .expect("session write lock must succeed while cancel is parked");
            assert!(write_guard.active_handle().is_some());
        }

        let close_res = disconnect(&slot, false, SAFETY_TIMEOUT, || {});
        assert_eq!(close_res, CloseSlotResult::Closed);
        saw_disconnect_rx
            .recv_timeout(SAFETY_TIMEOUT)
            .expect("cancel handler must observe disconnect");

        let cancel_res = worker.join().expect("cancel thread must not panic");
        assert_eq!(cancel_res, Err(SESSION_SWITCHED_MSG.to_string()));
        assert_eq!(state.cancel_blob_ids(), vec![HIGH_BIT_BLOB_ID]);
        assert_eq!(state.disconnect_calls.load(Ordering::Acquire), 1);
        assert_eq!(state.join_calls.load(Ordering::Acquire), 1);
    }

    // Invalid blobId rejects before calling session, and non-cancel commands still take lock.
    let slot = RwLock::new(SessionSlot::<FakeSession>::default());
    let epoch = AtomicU64::new(1);
    let (session, state) = FakeSession::new();
    install_fake(&slot, &epoch, 1, session);

    let mut bad_cmd = json!({ "type": "window_cancel_file_drop", "blobId": "bad" });
    assert!(dispatch_session_command(&slot, &mut bad_cmd, |_, _, _| Ok(())).is_err());
    assert_eq!(state.cancel_calls.load(Ordering::Acquire), 0);

    let mut locked_kind = String::new();
    let mut probe_cmd = json!({ "type": "probe_now" });
    let ok_res = dispatch_session_command(&slot, &mut probe_cmd, |g, kind, _| {
        assert!(g.active_handle().is_some());
        locked_kind = kind.to_string();
        Ok(())
    });
    assert_eq!(ok_res, Ok(()));
    assert_eq!(locked_kind, "probe_now");
    let res = disconnect(&slot, false, SAFETY_TIMEOUT, || {});
    assert_eq!(res, CloseSlotResult::Closed);
    assert_eq!(state.join_calls.load(Ordering::Acquire), 1);
}

#[test]
fn d3_out_of_order_borrows_early_return_and_panic_release_once_and_join_once() {
    let slot = Arc::new(RwLock::new(SessionSlot::<FakeSession>::default()));
    let epoch = AtomicU64::new(1);
    let (session, state) = FakeSession::new();
    let disconnect_rx = state.subscribe_disconnect();

    let (a_entered_tx, a_entered_rx) = mpsc::channel();
    let (a_release_tx, a_release_rx) = mpsc::channel();
    let (b_entered_tx, b_entered_rx) = mpsc::channel();
    let (b_release_tx, b_release_rx) = mpsc::channel();
    let (c_entered_tx, c_entered_rx) = mpsc::channel();
    let (c_release_tx, c_release_rx) = mpsc::channel();

    // Start handler 1 (Borrow A): released LAST (reverse order relative to B).
    session.push_start_handler(move |_, _| {
        a_entered_tx.send(()).unwrap();
        a_release_rx.recv_timeout(SAFETY_TIMEOUT).unwrap();
        Ok(101)
    });
    // Start handler 2 (Borrow C): panics while unwinding through guard drop.
    session.push_start_handler(move |_, _| {
        c_entered_tx.send(()).unwrap();
        c_release_rx.recv_timeout(SAFETY_TIMEOUT).unwrap();
        panic!("simulated file worker panic");
    });
    // Start handler 3 (early Err return while A, B, C are active).
    session.push_start_handler(|_, _| Err("early file error".to_string()));
    // Cancel handler (Borrow B): released BEFORE A.
    session.push_cancel_handler(move |_| {
        b_entered_tx.send(()).unwrap();
        b_release_rx.recv_timeout(SAFETY_TIMEOUT).unwrap();
        true
    });

    install_fake(&slot, &epoch, 1, session);

    let slot_a = Arc::clone(&slot);
    let handle_a = thread::spawn(move || {
        start_window_file_drop(&slot_a, 1, 0, 0, PathBuf::from("a.bin"), None)
    });
    a_entered_rx.recv_timeout(SAFETY_TIMEOUT).unwrap();

    let slot_c = Arc::clone(&slot);
    let handle_c = thread::spawn(move || {
        start_window_file_drop(&slot_c, 2, 0, 0, PathBuf::from("c.bin"), None)
    });
    c_entered_rx.recv_timeout(SAFETY_TIMEOUT).unwrap();

    // Early error return releases its borrow immediately while A and C remain in flight.
    let early_res = start_window_file_drop(&slot, 3, 0, 0, PathBuf::from("early.bin"), None);
    assert_eq!(early_res, Err("early file error".to_string()));

    let slot_b = Arc::clone(&slot);
    let handle_b = thread::spawn(move || {
        let mut cmd = json!({ "type": "window_cancel_file_drop", "blobId": 202u64 });
        dispatch_session_command(&slot_b, &mut cmd, |_, _, _| {
            panic!("cancel must branch before lock")
        })
    });
    b_entered_rx.recv_timeout(SAFETY_TIMEOUT).unwrap();

    let slot_close = Arc::clone(&slot);
    let closer = thread::spawn(move || disconnect(&slot_close, false, SAFETY_TIMEOUT, || {}));

    // Wait until closer has detached the slot, issued Disconnect, and entered borrow wait.
    disconnect_rx.recv_timeout(SAFETY_TIMEOUT).unwrap();
    assert_eq!(state.join_calls.load(Ordering::Acquire), 0);

    // 1) Release C -> panics and unwinds through SessionBorrowGuard::drop.
    c_release_tx.send(()).unwrap();
    assert!(handle_c.join().is_err(), "borrow C must unwind via panic");
    assert_eq!(state.join_calls.load(Ordering::Acquire), 0);

    // 2) Release B before A (reverse order).
    b_release_tx.send(()).unwrap();
    let res_b = handle_b.join().unwrap();
    assert_eq!(res_b, Err(SESSION_SWITCHED_MSG.to_string()));
    assert_eq!(state.join_calls.load(Ordering::Acquire), 0);

    // 3) Release A last -> closer wakes, unwraps unique Arc, and joins exactly once.
    a_release_tx.send(()).unwrap();
    let res_a = handle_a.join().unwrap();
    assert_eq!(res_a, Err(SESSION_SWITCHED_MSG.to_string()));
    assert_eq!(closer.join().unwrap(), CloseSlotResult::Closed);
    assert_eq!(state.join_calls.load(Ordering::Acquire), 1);
    assert_eq!(state.disconnect_calls.load(Ordering::Acquire), 1);
    assert_eq!(state.detach_terminals_calls.load(Ordering::Acquire), 1);
    assert!(slot.read().unwrap().active_handle().is_none());
}

#[test]
fn d4_stale_result_after_guard_release_is_rejected_without_cancelling_new_session() {
    // Part 1: start succeeds on old session, releases guard, pauses before identity check.
    let slot = Arc::new(RwLock::new(SessionSlot::<FakeSession>::default()));
    let epoch = AtomicU64::new(1);

    let (session1, state1) = FakeSession::new();
    session1.push_start_handler(|_, _| Ok(HIGH_BIT_BLOB_ID));
    install_fake(&slot, &epoch, 1, session1);

    let (released_tx, released_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let slot_bg = Arc::clone(&slot);
    let old_start = thread::spawn(move || {
        start_window_file_drop_with_hook(
            &slot_bg,
            7,
            1,
            2,
            PathBuf::from("same-id.bin"),
            None,
            move || {
                released_tx.send(()).unwrap();
                resume_rx.recv_timeout(SAFETY_TIMEOUT).unwrap();
            },
        )
    });

    // Wait until guard is released (closer must succeed immediately without Disconnect wait).
    released_rx.recv_timeout(SAFETY_TIMEOUT).unwrap();
    let close1 = disconnect(&slot, false, SAFETY_TIMEOUT, || {});
    assert_eq!(close1, CloseSlotResult::Closed);
    assert_eq!(state1.join_calls.load(Ordering::Acquire), 1);
    assert_eq!(state1.disconnect_calls.load(Ordering::Acquire), 0);

    // Install session #2 which also hands out the exact same HIGH_BIT_BLOB_ID.
    epoch.store(2, Ordering::Release);
    let (session2, state2) = FakeSession::new();
    session2.push_start_handler(|_, _| Ok(HIGH_BIT_BLOB_ID));
    install_fake(&slot, &epoch, 2, session2);
    let new_start = start_window_file_drop(&slot, 7, 1, 2, PathBuf::from("new.bin"), None);
    assert_eq!(new_start, Ok(HIGH_BIT_BLOB_ID));

    // Resume old operation's final identity check -> rejected; new session gets 0 cancel calls.
    resume_tx.send(()).unwrap();
    let old_start_res = old_start.join().unwrap();
    assert_eq!(old_start_res, Err(SESSION_SWITCHED_MSG.to_string()));
    assert_eq!(state2.cancel_calls.load(Ordering::Acquire), 0);
    assert!(state2.cancel_blob_ids().is_empty());

    // Part 2: cancel_window_file_drop gets `true`, releases guard, pauses before identity check.
    let (c_released_tx, c_released_rx) = mpsc::channel();
    let (c_resume_tx, c_resume_rx) = mpsc::channel();
    let slot_cancel = Arc::clone(&slot);
    let old_cancel = thread::spawn(move || {
        cancel_window_file_drop_with_hook(
            &slot_cancel,
            &json!({ "type": "window_cancel_file_drop", "blobId": HIGH_BIT_BLOB_ID }),
            move || {
                c_released_tx.send(()).unwrap();
                c_resume_rx.recv_timeout(SAFETY_TIMEOUT).unwrap();
            },
        )
    });

    c_released_rx.recv_timeout(SAFETY_TIMEOUT).unwrap();
    let close2 = disconnect(&slot, false, SAFETY_TIMEOUT, || {});
    assert_eq!(close2, CloseSlotResult::Closed);
    assert_eq!(state2.join_calls.load(Ordering::Acquire), 1);

    epoch.store(3, Ordering::Release);
    let (session3, state3) = FakeSession::new();
    install_fake(&slot, &epoch, 3, session3);

    c_resume_tx.send(()).unwrap();
    let old_cancel_res = old_cancel.join().unwrap();
    assert_eq!(old_cancel_res, Err(SESSION_SWITCHED_MSG.to_string()));
    assert_eq!(state3.cancel_calls.load(Ordering::Acquire), 0);
    let close3 = disconnect(&slot, false, SAFETY_TIMEOUT, || {});
    assert_eq!(close3, CloseSlotResult::Closed);
    assert_eq!(state3.join_calls.load(Ordering::Acquire), 1);
}

#[test]
fn d5_timed_out_borrow_enters_pending_reclaim_blocks_install_and_reclaims_once_after_release() {
    let slot = Arc::new(RwLock::new(SessionSlot::<FakeSession>::default()));
    let epoch = AtomicU64::new(1);
    let (session1, state1) = FakeSession::new();

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    session1.push_start_handler(move |_, _| {
        entered_tx.send(()).unwrap();
        release_rx.recv_timeout(SAFETY_TIMEOUT).unwrap();
        Ok(99)
    });
    install_fake(&slot, &epoch, 1, session1);

    let slot_bg = Arc::clone(&slot);
    let worker = thread::spawn(move || {
        start_window_file_drop(&slot_bg, 5, 0, 0, PathBuf::from("slow.bin"), None)
    });
    entered_rx.recv_timeout(SAFETY_TIMEOUT).unwrap();

    // Zero budget deterministically triggers the timeout -> PendingReclaim without real waiting.
    let close_res = disconnect(&slot, true, Duration::ZERO, || {});
    assert_eq!(close_res, CloseSlotResult::TimedOut);
    assert!(slot.read().unwrap().active_handle().is_none());
    assert_eq!(state1.lock_on_disconnect_calls.load(Ordering::Acquire), 1);
    assert_eq!(state1.detach_terminals_calls.load(Ordering::Acquire), 1);
    assert_eq!(state1.disconnect_calls.load(Ordering::Acquire), 1);
    assert_eq!(state1.join_calls.load(Ordering::Acquire), 0);

    // While borrow is active: repeated close is busy and never re-sends lock/detach/disconnect.
    let busy_res = disconnect(&slot, true, Duration::ZERO, || {});
    assert_eq!(busy_res, CloseSlotResult::StillBusy);
    assert_eq!(state1.lock_on_disconnect_calls.load(Ordering::Acquire), 1);
    assert_eq!(state1.detach_terminals_calls.load(Ordering::Acquire), 1);
    assert_eq!(state1.disconnect_calls.load(Ordering::Acquire), 1);
    assert_eq!(state1.join_calls.load(Ordering::Acquire), 0);

    // Parallel open cannot install while PendingReclaim still has an active borrow.
    epoch.store(2, Ordering::Release);
    let blocked_prep = prepare_for_open(&slot, &epoch, 2, Duration::ZERO, || {});
    assert_eq!(blocked_prep, OpenPrepOutcome::CleanupIncomplete);
    let (session2, state2) = FakeSession::new();
    let blocked_install = install_session(
        &slot,
        &epoch,
        2,
        session2,
        Duration::ZERO,
        || {},
        |_| panic!("must not install while PendingReclaim is busy"),
    );
    assert_eq!(blocked_install, InstallOutcome::CleanupIncomplete);
    assert_eq!(state2.join_calls.load(Ordering::Acquire), 1);
    assert_eq!(state1.join_calls.load(Ordering::Acquire), 0);

    // Release the wedged borrow guard -> next open reclaims old handle ONCE, then installs new.
    release_tx.send(()).unwrap();
    let worker_res = worker.join().unwrap();
    assert_eq!(worker_res, Err(SESSION_SWITCHED_MSG.to_string()));

    epoch.store(3, Ordering::Release);
    let ready_prep = prepare_for_open(&slot, &epoch, 3, SAFETY_TIMEOUT, || {});
    assert_eq!(ready_prep, OpenPrepOutcome::Ready);
    assert_eq!(state1.join_calls.load(Ordering::Acquire), 1);
    assert_eq!(state1.lock_on_disconnect_calls.load(Ordering::Acquire), 1);
    assert_eq!(state1.detach_terminals_calls.load(Ordering::Acquire), 1);
    assert_eq!(state1.disconnect_calls.load(Ordering::Acquire), 1);

    let (session3, state3) = FakeSession::new();
    install_fake(&slot, &epoch, 3, session3);
    assert!(slot.read().unwrap().active_handle().is_some());
    let close3 = disconnect(&slot, false, SAFETY_TIMEOUT, || {});
    assert_eq!(close3, CloseSlotResult::Closed);
    assert_eq!(state3.join_calls.load(Ordering::Acquire), 1);
}

#[test]
fn d6_baseline_close_lock_remote_epoch_stale_open_and_failed_open_preserve_semantics() {
    let slot = Arc::new(RwLock::new(SessionSlot::<FakeSession>::default()));
    let epoch = AtomicU64::new(1);

    // 1) No file op + normal close (lock_remote = false): direct detach_terminals -> join.
    let (s1, st1) = FakeSession::new();
    let mut detach_count = 0usize;
    install_fake(&slot, &epoch, 1, s1);
    assert_eq!(
        disconnect(&slot, false, SAFETY_TIMEOUT, || {
            detach_count += 1;
        }),
        CloseSlotResult::Closed
    );
    assert_eq!(detach_count, 1);
    assert_eq!(st1.events(), vec!["detach_terminals", "join"]);
    assert_eq!(
        disconnect(&slot, false, SAFETY_TIMEOUT, || {
            detach_count += 1;
        }),
        CloseSlotResult::Idle
    );
    assert_eq!(detach_count, 1);

    // 2) No file op + lock-remote close: lock_remote -> detach_terminals -> join.
    epoch.store(2, Ordering::Release);
    let (s2, st2) = FakeSession::new();
    install_fake(&slot, &epoch, 2, s2);
    let close2 = disconnect(&slot, true, SAFETY_TIMEOUT, || {});
    assert_eq!(close2, CloseSlotResult::Closed);
    let ev2 = st2.events();
    assert_eq!(ev2, vec!["lock_remote", "detach_terminals", "join"]);

    // 3) Stale open cannot close newer handle or install; stale handle is joined outside lock.
    epoch.store(10, Ordering::Release);
    let (s3, st3) = FakeSession::new();
    install_fake(&slot, &epoch, 10, s3);
    epoch.store(11, Ordering::Release);

    assert_eq!(
        prepare_for_open(&slot, &epoch, 10, SAFETY_TIMEOUT, || {
            panic!("stale open must not detach active session")
        }),
        OpenPrepOutcome::Cancelled
    );
    assert_eq!(st3.join_calls.load(Ordering::Acquire), 0);
    assert!(slot.read().unwrap().active_handle().is_some());

    let (stale_handle, stale_state) = FakeSession::new();
    let stale_install = install_session(
        &slot,
        &epoch,
        10,
        stale_handle,
        SAFETY_TIMEOUT,
        || panic!("stale install must not detach active session"),
        |_| panic!("stale install must not invoke on_install"),
    );
    assert_eq!(stale_install, InstallOutcome::Cancelled);
    assert_eq!(stale_state.join_calls.load(Ordering::Acquire), 1);
    assert_eq!(st3.join_calls.load(Ordering::Acquire), 0);

    // 4) Install hitting an existing active session retires it via the unique close path first.
    let (s4, st4) = FakeSession::new();
    let order = std::cell::RefCell::new(Vec::new());
    let replace_outcome = install_session(
        &slot,
        &epoch,
        11,
        s4,
        SAFETY_TIMEOUT,
        || order.borrow_mut().push("detach_old"),
        |_| order.borrow_mut().push("install_new"),
    );
    assert_eq!(replace_outcome, InstallOutcome::Installed);
    assert_eq!(order.into_inner(), vec!["detach_old", "install_new"]);
    assert_eq!(st3.events(), vec!["detach_terminals", "join"]);
    assert_eq!(st4.join_calls.load(Ordering::Acquire), 0);

    // 5) Closing state blocks parallel open and makes repeated close idempotent.
    let (b_entered_tx, b_entered_rx) = mpsc::channel();
    let (b_release_tx, b_release_rx) = mpsc::channel();
    let disconnect_rx = st4.subscribe_disconnect();
    {
        let g = slot.read().unwrap();
        g.active_handle().unwrap().push_start_handler(move |_, _| {
            b_entered_tx.send(()).unwrap();
            b_release_rx.recv_timeout(SAFETY_TIMEOUT).unwrap();
            Ok(55)
        });
    }
    let slot_drop = Arc::clone(&slot);
    let drop_worker = thread::spawn(move || {
        start_window_file_drop(&slot_drop, 4, 0, 0, PathBuf::from("closing.bin"), None)
    });
    b_entered_rx.recv_timeout(SAFETY_TIMEOUT).unwrap();

    let slot_close = Arc::clone(&slot);
    let closer = thread::spawn(move || disconnect(&slot_close, false, SAFETY_TIMEOUT, || {}));
    disconnect_rx.recv_timeout(SAFETY_TIMEOUT).unwrap();

    let dup_close = disconnect(&slot, false, SAFETY_TIMEOUT, || {});
    assert_eq!(dup_close, CloseSlotResult::AlreadyClosing);
    epoch.store(12, Ordering::Release);
    let prep_closing = prepare_for_open(&slot, &epoch, 12, SAFETY_TIMEOUT, || {});
    assert_eq!(prep_closing, OpenPrepOutcome::CleanupIncomplete);
    let (s_bypass, st_bypass) = FakeSession::new();
    let bypass_install = install_session(
        &slot,
        &epoch,
        12,
        s_bypass,
        SAFETY_TIMEOUT,
        || {},
        |_| panic!("parallel open must not bypass Closing"),
    );
    assert_eq!(bypass_install, InstallOutcome::CleanupIncomplete);
    assert_eq!(st_bypass.join_calls.load(Ordering::Acquire), 1);

    b_release_tx.send(()).unwrap();
    let drop_res = drop_worker.join().unwrap();
    assert_eq!(drop_res, Err(SESSION_SWITCHED_MSG.to_string()));
    assert_eq!(closer.join().unwrap(), CloseSlotResult::Closed);
    assert_eq!(st4.join_calls.load(Ordering::Acquire), 1);

    // 6) Pure failed open advancing `session_epoch` does NOT invalidate a still-active session.
    epoch.store(20, Ordering::Release);
    let (s5, st5) = FakeSession::new();
    s5.push_start_handler(|_, _| Ok(HIGH_BIT_BLOB_ID));
    s5.push_cancel_handler(|_| true);
    install_fake(&slot, &epoch, 20, s5);

    let start_ok = start_window_file_drop_with_hook(
        &slot,
        9,
        0,
        0,
        PathBuf::from("still-alive.bin"),
        None,
        || {
            // Simulate a failed open_session advancing session_epoch without touching the slot.
            epoch.fetch_add(1, Ordering::AcqRel);
        },
    );
    assert_eq!(start_ok, Ok(HIGH_BIT_BLOB_ID));

    let cancel_ok = cancel_window_file_drop_with_hook(
        &slot,
        &json!({ "type": "window_cancel_file_drop", "blobId": HIGH_BIT_BLOB_ID }),
        || {
            epoch.fetch_add(1, Ordering::AcqRel);
        },
    );
    assert_eq!(cancel_ok, Ok(()));

    let close5 = disconnect(&slot, false, SAFETY_TIMEOUT, || {});
    assert_eq!(close5, CloseSlotResult::Closed);
    assert_eq!(st5.join_calls.load(Ordering::Acquire), 1);
    let no_session_res = start_window_file_drop(&slot, 9, 0, 0, PathBuf::from("none.bin"), None);
    assert_eq!(no_session_res, Err(NO_ACTIVE_SESSION_MSG.to_string()));
}

#[test]
fn delayed_disconnect_cannot_close_the_replacement_or_skip_a_still_active_session() {
    let slot = RwLock::new(SessionSlot::<FakeSession>::default());
    let epoch = AtomicU64::new(1);
    let (old, old_state) = FakeSession::new();
    install_fake(&slot, &epoch, 1, old);
    let old_target = slot.read().unwrap().disconnect_target();
    epoch.store(3, Ordering::Release);
    let (replacement, state) = FakeSession::new();
    install_fake(&slot, &epoch, 3, replacement);
    assert_eq!(old_state.join_calls.load(Ordering::Acquire), 1);
    close_slot(&slot, old_target, true, Duration::ZERO, || {
        panic!("late disconnect reset the new sink")
    });
    assert!(state.events().is_empty());
    let target = slot.read().unwrap().disconnect_target();
    // Another open attempt fails before installing a new session.
    epoch.fetch_add(1, Ordering::AcqRel);
    assert_eq!(
        close_slot(&slot, target, true, Duration::ZERO, || {}),
        CloseSlotResult::Closed
    );
    assert_eq!(state.events(), ["lock_remote", "detach_terminals", "join"]);
}

#[test]
fn unexpected_handle_owner_prevents_join_until_the_next_reclaim() {
    let slot = RwLock::new(SessionSlot::<FakeSession>::default());
    let epoch = AtomicU64::new(1);
    let (session, state) = FakeSession::new();
    install_fake(&slot, &epoch, 1, session);
    let extra = match &*slot.read().unwrap() {
        SessionSlot::Active(active) => Arc::clone(&active.handle),
        _ => panic!("no active session"),
    };
    assert_eq!(
        disconnect(&slot, true, Duration::ZERO, || {}),
        CloseSlotResult::RefLeak
    );
    assert!(slot.try_write().unwrap().active_handle().is_none());
    assert_eq!(state.events(), ["lock_remote", "detach_terminals"]);
    drop(extra);
    assert_eq!(
        disconnect(&slot, true, Duration::ZERO, || panic!("double detach")),
        CloseSlotResult::Closed
    );
    assert_eq!(state.events(), ["lock_remote", "detach_terminals", "join"]);
}

#[test]
fn detach_and_install_drop_retired_resources_outside_session_lock() {
    struct Cleanup<'a>(&'a RwLock<SessionSlot<FakeSession>>, &'a AtomicUsize);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            assert!(
                self.0.try_write().is_ok(),
                "resource cleanup held the session lock"
            );
            self.1.fetch_add(1, Ordering::Relaxed);
        }
    }
    let slot = RwLock::new(SessionSlot::<FakeSession>::default());
    let epoch = AtomicU64::new(1);
    let count = AtomicUsize::new(0);
    let (old, _) = FakeSession::new();
    install_fake(&slot, &epoch, 1, old);
    let (new, _) = FakeSession::new();
    let retire = || Cleanup(&slot, &count);
    assert_eq!(
        install_session(&slot, &epoch, 1, new, Duration::ZERO, retire, |_| retire()),
        InstallOutcome::Installed
    );
    assert_eq!(count.load(Ordering::Relaxed), 2);
    let target = slot.read().unwrap().disconnect_target();
    assert_eq!(
        close_slot(&slot, target, false, Duration::ZERO, retire),
        CloseSlotResult::Closed
    );
    assert_eq!(count.load(Ordering::Relaxed), 3);
}

#[test]
fn panic_during_close_does_not_wedge_reopen_or_join_twice() {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    for phase in ["lock_remote", "detach_terminals", "disconnect", "join"] {
        let slot = RwLock::new(SessionSlot::<FakeSession>::default());
        let epoch = AtomicU64::new(1);
        let (old, state) = FakeSession::new();
        install_fake(&slot, &epoch, 1, old);
        *state.panic_at.lock().unwrap() = Some(phase);
        let borrow = (phase == "disconnect").then(|| super::borrow_active_session(&slot).unwrap());
        assert!(catch_unwind(AssertUnwindSafe(|| disconnect(
            &slot,
            true,
            Duration::ZERO,
            || {}
        )))
        .is_err());
        if borrow.is_some() {
            assert_eq!(
                prepare_for_open(&slot, &epoch, 1, Duration::ZERO, || {}),
                OpenPrepOutcome::CleanupIncomplete
            );
        }
        drop(borrow);
        assert_eq!(
            prepare_for_open(&slot, &epoch, 1, Duration::ZERO, || {}),
            OpenPrepOutcome::Ready,
            "{phase}"
        );
        assert_eq!(state.join_calls.load(Ordering::Acquire), 1, "{phase}");
        assert_eq!(state.lock_on_disconnect_calls.load(Ordering::Acquire), 1);
        let (new, _) = FakeSession::new();
        install_fake(&slot, &epoch, 1, new);
        assert_eq!(
            disconnect(&slot, false, Duration::ZERO, || {}),
            CloseSlotResult::Closed
        );
    }
}

#[test]
fn panic_while_releasing_media_allows_reclaim() {
    struct FailRelease;
    impl Drop for FailRelease {
        fn drop(&mut self) {
            panic!("injected media release failure");
        }
    }
    let slot = RwLock::new(SessionSlot::<FakeSession>::default());
    let epoch = AtomicU64::new(1);
    let (old, state) = FakeSession::new();
    install_fake(&slot, &epoch, 1, old);
    let target = slot.read().unwrap().disconnect_target();
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        close_slot(&slot, target, false, Duration::ZERO, || FailRelease)
    }))
    .is_err());
    assert_eq!(
        prepare_for_open(&slot, &epoch, 1, Duration::ZERO, || {}),
        OpenPrepOutcome::Ready
    );
    assert_eq!(state.join_calls.load(Ordering::Acquire), 1);
}

#[test]
fn peer_supports_password_verify_enforces_active_and_running_across_slot_states() {
    let slot = RwLock::new(SessionSlot::<FakeSession>::default());
    let epoch = AtomicU64::new(1);

    // Idle slot -> false.
    assert!(!peer_supports_password_verify(&slot));

    // Active(running=true, supports=false) -> false.
    let (session, state) = FakeSession::new();
    install_fake(&slot, &epoch, 1, session);
    assert!(!peer_supports_password_verify(&slot));

    // Active(running=true, supports=true) -> true.
    state
        .supports_password_verify
        .store(true, Ordering::Release);
    assert!(peer_supports_password_verify(&slot));

    // Session thread exited before disconnect_session cleared slot -> must return false.
    state.running.store(false, Ordering::Release);
    assert!(!peer_supports_password_verify(&slot));

    // Restore running=true and hold an in-flight borrow so close_slot times out into PendingReclaim.
    state.running.store(true, Ordering::Release);
    assert!(peer_supports_password_verify(&slot));
    let borrow = super::borrow_active_session(&slot).expect("active borrow");
    assert_eq!(
        disconnect(&slot, false, Duration::ZERO, || {}),
        CloseSlotResult::TimedOut
    );
    // PendingReclaim -> false even though the old handle still reports running && supports.
    assert!(!peer_supports_password_verify(&slot));
    drop(borrow);

    // Closing state -> false.
    let (closing_entered_tx, closing_entered_rx) = mpsc::channel();
    let (release_close_tx, release_close_rx) = mpsc::channel();
    let slot = Arc::new(RwLock::new(SessionSlot::<FakeSession>::default()));
    let (session2, state2) = FakeSession::new();
    state2
        .supports_password_verify
        .store(true, Ordering::Release);
    install_fake(&slot, &epoch, 1, session2);
    struct Gate(mpsc::Sender<()>, mpsc::Receiver<()>);
    impl Drop for Gate {
        fn drop(&mut self) {
            let _ = self.0.send(());
            let _ = self.1.recv_timeout(SAFETY_TIMEOUT);
        }
    }
    let target = slot.read().unwrap().disconnect_target();
    let slot_bg = Arc::clone(&slot);
    let closer = thread::spawn(move || {
        close_slot(&slot_bg, target, false, SAFETY_TIMEOUT, move || {
            Gate(closing_entered_tx, release_close_rx)
        })
    });
    closing_entered_rx
        .recv_timeout(SAFETY_TIMEOUT)
        .expect("closer entered Closing");
    assert!(!peer_supports_password_verify(&slot));
    let _ = release_close_tx.send(());
    assert_eq!(closer.join().unwrap(), CloseSlotResult::Closed);
    assert!(!peer_supports_password_verify(&slot));
}
