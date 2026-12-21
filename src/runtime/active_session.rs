use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant};

use rc_client_core::session_bridge::{SessionCommand, SessionHandle};
use serde_json::Value;

use super::window_drop;

pub(super) const NO_ACTIVE_SESSION_MSG: &str = "当前无活动会话";
pub(super) const SESSION_SWITCHED_MSG: &str = "会话已切换，操作结果未确认";

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_CLOSE_TOKEN: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SessionId(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CloseToken(u64);

fn next_session_id() -> SessionId {
    SessionId(NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed))
}

fn next_close_token() -> CloseToken {
    CloseToken(NEXT_CLOSE_TOKEN.fetch_add(1, Ordering::Relaxed))
}

struct BorrowState {
    in_flight: Mutex<usize>,
    drained: Condvar,
}

impl BorrowState {
    fn new() -> Self {
        Self {
            in_flight: Mutex::new(0),
            drained: Condvar::new(),
        }
    }

    fn has_in_flight(&self) -> bool {
        *self.in_flight.lock().unwrap_or_else(|e| e.into_inner()) > 0
    }
}

pub(super) trait ManagedSession {
    fn is_running(&self) -> bool;
    fn peer_supports_password_verify(&self) -> bool;
    fn request_lock_on_disconnect(&self);
    fn detach_all_terminals(&self);
    fn send_disconnect(&self);
    fn join_session(self);
    fn start_window_file_drop(
        &self,
        window_id: u32,
        x: i32,
        y: i32,
        source_path: PathBuf,
        override_filename: Option<String>,
    ) -> Result<u64, String>;
    fn cancel_window_file_drop(&self, blob_id: u64) -> bool;
}

impl ManagedSession for SessionHandle {
    fn is_running(&self) -> bool {
        SessionHandle::is_running(self)
    }

    fn peer_supports_password_verify(&self) -> bool {
        SessionHandle::peer_supports_password_verify(self)
    }

    fn request_lock_on_disconnect(&self) {
        SessionHandle::request_lock_on_disconnect(self);
    }

    fn detach_all_terminals(&self) {
        let _ = self.tools().detach_all_terminals();
    }

    fn send_disconnect(&self) {
        self.send(SessionCommand::Disconnect);
    }

    fn join_session(self) {
        self.join();
    }

    fn start_window_file_drop(
        &self,
        window_id: u32,
        x: i32,
        y: i32,
        source_path: PathBuf,
        override_name: Option<String>,
    ) -> Result<u64, String> {
        SessionHandle::start_window_file_drop(self, window_id, x, y, source_path, override_name)
    }

    fn cancel_window_file_drop(&self, blob_id: u64) -> bool {
        SessionHandle::cancel_window_file_drop(self, blob_id)
    }
}

pub(super) struct ActiveSession<H = SessionHandle> {
    id: SessionId,
    handle: Arc<H>,
    borrow_state: Arc<BorrowState>,
}

impl<H> ActiveSession<H> {
    fn new(handle: H) -> Self {
        Self {
            id: next_session_id(),
            handle: Arc::new(handle),
            borrow_state: Arc::new(BorrowState::new()),
        }
    }

    fn has_in_flight_borrows(&self) -> bool {
        self.borrow_state.has_in_flight()
    }
}

#[derive(Default)]
pub(super) enum SessionSlot<H = SessionHandle> {
    #[default]
    Idle,
    Active(ActiveSession<H>),
    Closing(CloseToken),
    PendingReclaim(ActiveSession<H>),
}

pub(super) enum CloseCondition<'a> {
    Opening(&'a AtomicU64, u64),
    Disconnect(Option<SessionId>),
}

impl<H> SessionSlot<H> {
    // Capture under the same read lock as the disconnect decision. A failed
    // open can change the epoch without replacing the session being closed.
    pub(super) fn disconnect_target(&self) -> CloseCondition<'static> {
        CloseCondition::Disconnect(self.session_id())
    }

    fn session_id(&self) -> Option<SessionId> {
        match self {
            Self::Active(active) | Self::PendingReclaim(active) => Some(active.id),
            Self::Idle | Self::Closing(_) => None,
        }
    }

    /// Returns a shared reference only while a session is actively installed.
    pub(super) fn active_handle(&self) -> Option<&H> {
        match self {
            Self::Active(active) => Some(active.handle.as_ref()),
            Self::Idle | Self::Closing(_) | Self::PendingReclaim(_) => None,
        }
    }
}

struct SessionBorrowGuard<H> {
    id: SessionId,
    handle: Option<Arc<H>>,
    borrow_state: Arc<BorrowState>,
}

impl<H> SessionBorrowGuard<H> {
    fn id(&self) -> SessionId {
        self.id
    }

    fn handle(&self) -> &H {
        self.handle
            .as_deref()
            .expect("SessionBorrowGuard handle is present until Drop")
    }
}

impl<H> Drop for SessionBorrowGuard<H> {
    fn drop(&mut self) {
        // Drop the strong handle reference BEFORE decrementing `in_flight` and notifying
        // the closer so `Arc::try_unwrap` is race-free once `in_flight` reaches zero.
        drop(self.handle.take());
        let mut in_flight = self
            .borrow_state
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        debug_assert!(*in_flight > 0, "SessionBorrowGuard in_flight underflow");
        *in_flight = in_flight.saturating_sub(1);
        if *in_flight == 0 {
            self.borrow_state.drained.notify_all();
        }
    }
}

fn borrow_active_session<H>(slot: &RwLock<SessionSlot<H>>) -> Option<SessionBorrowGuard<H>> {
    let guard = slot.read().unwrap_or_else(|e| e.into_inner());
    let SessionSlot::Active(active) = &*guard else {
        return None;
    };
    {
        let mut in_flight = active
            .borrow_state
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *in_flight += 1;
    }
    Some(SessionBorrowGuard {
        id: active.id,
        handle: Some(Arc::clone(&active.handle)),
        borrow_state: Arc::clone(&active.borrow_state),
    })
}

fn is_same_active_running<H: ManagedSession>(
    slot: &RwLock<SessionSlot<H>>,
    expected_id: SessionId,
) -> bool {
    let guard = slot.read().unwrap_or_else(|e| e.into_inner());
    matches!(
        &*guard,
        SessionSlot::Active(active) if active.id == expected_id && active.handle.is_running()
    )
}

fn with_borrowed_session_with_hook<H, T, F, Hook>(
    slot: &RwLock<SessionSlot<H>>,
    op: F,
    after_release: Hook,
) -> Result<T, String>
where
    H: ManagedSession,
    F: FnOnce(&H) -> T,
    Hook: FnOnce(),
{
    let Some(guard) = borrow_active_session(slot) else {
        return Err(NO_ACTIVE_SESSION_MSG.to_string());
    };
    let output = op(guard.handle());
    let borrowed_id = guard.id();
    drop(guard);
    after_release();
    if !is_same_active_running(slot, borrowed_id) {
        return Err(SESSION_SWITCHED_MSG.to_string());
    }
    Ok(output)
}

pub(super) fn start_window_file_drop<H: ManagedSession>(
    slot: &RwLock<SessionSlot<H>>,
    window_id: u32,
    x: i32,
    y: i32,
    source_path: PathBuf,
    override_filename: Option<String>,
) -> Result<u64, String> {
    start_window_file_drop_with_hook(slot, window_id, x, y, source_path, override_filename, || {})
}

pub(super) fn start_window_file_drop_with_hook<H, Hook>(
    slot: &RwLock<SessionSlot<H>>,
    window_id: u32,
    x: i32,
    y: i32,
    source_path: PathBuf,
    override_filename: Option<String>,
    after_release: Hook,
) -> Result<u64, String>
where
    H: ManagedSession,
    Hook: FnOnce(),
{
    with_borrowed_session_with_hook(
        slot,
        |handle| handle.start_window_file_drop(window_id, x, y, source_path, override_filename),
        after_release,
    )?
}

pub(super) fn cancel_window_file_drop<H: ManagedSession>(
    slot: &RwLock<SessionSlot<H>>,
    cmd_json: &Value,
) -> Result<(), String> {
    cancel_window_file_drop_with_hook(slot, cmd_json, || {})
}

pub(super) fn cancel_window_file_drop_with_hook<H, Hook>(
    slot: &RwLock<SessionSlot<H>>,
    cmd_json: &Value,
    after_release: Hook,
) -> Result<(), String>
where
    H: ManagedSession,
    Hook: FnOnce(),
{
    with_borrowed_session_with_hook(
        slot,
        |handle| {
            window_drop::cancel_window_file_drop(cmd_json, |id| handle.cancel_window_file_drop(id))
        },
        after_release,
    )?
}

/// Returns `true` only when an active session is installed, still running, and its peer advertised
/// online password verification support.
pub(super) fn peer_supports_password_verify<H: ManagedSession>(
    slot: &RwLock<SessionSlot<H>>,
) -> bool {
    let guard = slot.read().unwrap_or_else(|e| e.into_inner());
    guard
        .active_handle()
        .is_some_and(|h| h.is_running() && h.peer_supports_password_verify())
}

/// Branches `window_cancel_file_drop` before acquiring the general session read lock so
/// synchronous file-thread cancellation never holds `slot.read()`.
pub(super) fn dispatch_session_command<'slot, H, F>(
    slot: &'slot RwLock<SessionSlot<H>>,
    cmd_json: &mut Value,
    on_locked_command: F,
) -> Result<(), String>
where
    H: ManagedSession,
    F: FnOnce(RwLockReadGuard<'slot, SessionSlot<H>>, &str, &mut Value) -> Result<(), String>,
{
    let kind = cmd_json["type"].as_str().unwrap_or("").to_string();
    if kind == "window_cancel_file_drop" {
        return cancel_window_file_drop(slot, cmd_json);
    }
    let guard = slot.read().unwrap_or_else(|e| e.into_inner());
    if guard.active_handle().is_none() {
        return Err(NO_ACTIVE_SESSION_MSG.to_string());
    }
    on_locked_command(guard, &kind, cmd_json)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CloseSlotResult {
    Idle,
    Closed,
    AlreadyClosing,
    StillBusy,
    TimedOut,
    RefLeak,
    Superseded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OpenPrepOutcome {
    Ready,
    Cancelled,
    CleanupIncomplete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InstallOutcome {
    Installed,
    Cancelled,
    CleanupIncomplete,
}

enum DetachLocked<H> {
    Idle,
    AlreadyClosing,
    StillBusy,
    Detached {
        old: ActiveSession<H>,
        token: CloseToken,
        is_reclaim: bool,
    },
}

fn detach_for_close_locked<H, OnDetach>(
    slot: &mut SessionSlot<H>,
    on_detach_active: OnDetach,
) -> DetachLocked<H>
where
    OnDetach: FnOnce(),
{
    match slot {
        SessionSlot::Idle => DetachLocked::Idle,
        SessionSlot::Closing(_) => DetachLocked::AlreadyClosing,
        SessionSlot::PendingReclaim(old) => {
            if old.has_in_flight_borrows() {
                DetachLocked::StillBusy
            } else {
                let token = next_close_token();
                let old = match std::mem::replace(slot, SessionSlot::Closing(token)) {
                    SessionSlot::PendingReclaim(old) => old,
                    _ => unreachable!(),
                };
                DetachLocked::Detached {
                    old,
                    token,
                    is_reclaim: true,
                }
            }
        }
        SessionSlot::Active(_) => {
            // Run the callback before committing Closing. If it unwinds, the
            // existing handle is still owned by the slot and can be closed again.
            on_detach_active();
            let token = next_close_token();
            let old = match std::mem::replace(slot, SessionSlot::Closing(token)) {
                SessionSlot::Active(old) => old,
                _ => unreachable!(),
            };
            DetachLocked::Detached {
                old,
                token,
                is_reclaim: false,
            }
        }
    }
}

/// JNI catches panics. Never strand the slot in Closing if cleanup unwinds.
/// Keep ownership for later reclaim until join takes the unique handle.
struct ClosingSlotGuard<'a, H> {
    slot: &'a RwLock<SessionSlot<H>>,
    token: CloseToken,
    reclaim: Option<ActiveSession<H>>,
}

impl<H> Drop for ClosingSlotGuard<'_, H> {
    fn drop(&mut self) {
        let mut slot = self.slot.write().unwrap_or_else(|e| e.into_inner());
        if matches!(*slot, SessionSlot::Closing(token) if token == self.token) {
            *slot = match self.reclaim.take() {
                Some(old) => SessionSlot::PendingReclaim(old),
                None => SessionSlot::Idle,
            };
        }
    }
}

fn finish_detached_close<H: ManagedSession, Cleanup>(
    slot: &RwLock<SessionSlot<H>>,
    session: ActiveSession<H>,
    token: CloseToken,
    is_reclaim: bool,
    lock_remote: bool,
    borrow_wait_budget: Duration,
    cleanup: Option<Cleanup>,
) -> CloseSlotResult {
    let mut closing = ClosingSlotGuard {
        slot,
        token,
        reclaim: Some(session),
    };
    drop(cleanup);
    let session = closing.reclaim.as_ref().expect("detached session");
    if !is_reclaim {
        if lock_remote {
            session.handle.request_lock_on_disconnect();
        }
        session.handle.detach_all_terminals();
    }

    if session.has_in_flight_borrows() {
        let deadline = Instant::now() + borrow_wait_budget;
        if !is_reclaim {
            session.handle.send_disconnect();
        }
        let mut in_flight = session
            .borrow_state
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *in_flight > 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                let (guard, _) = session
                    .borrow_state
                    .drained
                    .wait_timeout_while(in_flight, remaining, |n| *n > 0)
                    .unwrap_or_else(|e| e.into_inner());
                in_flight = guard;
            }
        }
        if *in_flight > 0 {
            // The count lock is released before the closing guard takes the slot lock.
            drop(in_flight);
            return CloseSlotResult::TimedOut;
        }
    }

    let ActiveSession {
        id,
        handle,
        borrow_state,
    } = closing.reclaim.take().expect("detached session");
    match Arc::try_unwrap(handle) {
        Ok(unique_handle) => {
            unique_handle.join_session();
            CloseSlotResult::Closed
        }
        Err(shared_handle) => {
            closing.reclaim = Some(ActiveSession {
                id,
                handle: shared_handle,
                borrow_state,
            });
            CloseSlotResult::RefLeak
        }
    }
}

pub(super) fn close_slot<H, OnDetach, Cleanup>(
    slot: &RwLock<SessionSlot<H>>,
    condition: CloseCondition<'_>,
    lock_remote: bool,
    borrow_wait_budget: Duration,
    on_detach_active: OnDetach,
) -> CloseSlotResult
where
    H: ManagedSession,
    OnDetach: FnOnce() -> Cleanup,
{
    // Only detach registry state under the slot lock. Native resource cleanup
    // returned by the callback may block, so drop it after releasing the lock.
    let mut cleanup = None;
    let detached = {
        let mut guard = slot.write().unwrap_or_else(|e| e.into_inner());
        let matches = match condition {
            CloseCondition::Opening(epoch, expected) => epoch.load(Ordering::Acquire) == expected,
            CloseCondition::Disconnect(id) => guard.session_id() == id,
        };
        if !matches {
            return CloseSlotResult::Superseded;
        }
        detach_for_close_locked(&mut guard, || cleanup = Some(on_detach_active()))
    };
    match detached {
        DetachLocked::Idle => CloseSlotResult::Idle,
        DetachLocked::AlreadyClosing => CloseSlotResult::AlreadyClosing,
        DetachLocked::StillBusy => CloseSlotResult::StillBusy,
        DetachLocked::Detached {
            old,
            token,
            is_reclaim,
        } => finish_detached_close(
            slot,
            old,
            token,
            is_reclaim,
            lock_remote,
            borrow_wait_budget,
            cleanup,
        ),
    }
}

pub(super) fn prepare_for_open<H, OnDetach, Cleanup>(
    slot: &RwLock<SessionSlot<H>>,
    epoch: &AtomicU64,
    expected_epoch: u64,
    borrow_wait_budget: Duration,
    on_detach_active: OnDetach,
) -> OpenPrepOutcome
where
    H: ManagedSession,
    OnDetach: FnOnce() -> Cleanup,
{
    match close_slot(
        slot,
        CloseCondition::Opening(epoch, expected_epoch),
        false,
        borrow_wait_budget,
        on_detach_active,
    ) {
        CloseSlotResult::Idle | CloseSlotResult::Closed => {
            if epoch.load(Ordering::Acquire) != expected_epoch {
                OpenPrepOutcome::Cancelled
            } else {
                OpenPrepOutcome::Ready
            }
        }
        CloseSlotResult::Superseded => OpenPrepOutcome::Cancelled,
        CloseSlotResult::AlreadyClosing
        | CloseSlotResult::StillBusy
        | CloseSlotResult::TimedOut
        | CloseSlotResult::RefLeak => OpenPrepOutcome::CleanupIncomplete,
    }
}

pub(super) fn install_session<H, OnDetach, OnInstall, Cleanup, OnInstallCleanup>(
    slot: &RwLock<SessionSlot<H>>,
    epoch: &AtomicU64,
    expected_epoch: u64,
    handle: H,
    borrow_wait_budget: Duration,
    mut on_detach_active: OnDetach,
    on_install: OnInstall,
) -> InstallOutcome
where
    H: ManagedSession,
    OnDetach: FnMut() -> Cleanup,
    OnInstall: FnOnce(&H) -> OnInstallCleanup,
{
    // Keep the uninstalled handle local until we can publish it under the epoch check.
    // No handle may be joined while holding the slot lock.
    let failure = loop {
        let mut cleanup = None;
        let detached = {
            let mut guard = slot.write().unwrap_or_else(|e| e.into_inner());
            if epoch.load(Ordering::Acquire) != expected_epoch {
                break InstallOutcome::Cancelled;
            }
            if matches!(*guard, SessionSlot::Idle) {
                let retired = on_install(&handle);
                *guard = SessionSlot::Active(ActiveSession::new(handle));
                drop(guard);
                drop(retired);
                return InstallOutcome::Installed;
            }
            detach_for_close_locked(&mut guard, || cleanup = Some(on_detach_active()))
        };
        let DetachLocked::Detached {
            old,
            token,
            is_reclaim,
        } = detached
        else {
            break InstallOutcome::CleanupIncomplete;
        };
        if finish_detached_close(
            slot,
            old,
            token,
            is_reclaim,
            false,
            borrow_wait_budget,
            cleanup,
        ) != CloseSlotResult::Closed
        {
            break InstallOutcome::CleanupIncomplete;
        }
    };
    handle.join_session();
    failure
}

pub(super) fn log_close_anomaly(context: &str, result: CloseSlotResult) {
    let reason = match result {
        CloseSlotResult::Idle
        | CloseSlotResult::Closed
        | CloseSlotResult::AlreadyClosing
        | CloseSlotResult::Superseded => return,
        CloseSlotResult::StillBusy => "pending_reclaim_busy",
        CloseSlotResult::TimedOut => "borrow_drain_timeout",
        CloseSlotResult::RefLeak => "unexpected_arc_ref_leak",
    };
    if rc_client_core::debug_log::is_debug_log_enabled() {
        let msg = format!("session.close_incomplete context={context} reason={reason}");
        rc_client_core::debug_log::log_client_event(&msg);
    }
}

#[cfg(test)]
mod tests;
