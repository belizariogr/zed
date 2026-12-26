//! How requests notice that their answer is no longer wanted.

use std::{
    cell::RefCell,
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use parking_lot::Mutex;

/// The request was cancelled by the editor, or an edit is waiting for the workspace. Pass it up with
/// `?`; the server answers with `ContentModified` or runs the request again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the request was cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// Belongs to one request of the editor.
#[derive(Clone, Debug, Default)]
pub struct RequestToken(Arc<RequestState>);

#[derive(Debug, Default)]
struct RequestState {
    is_cancelled: AtomicBool,
    insists_until: Mutex<Option<Instant>>,
}

impl RequestToken {
    /// For `$/cancelRequest`.
    pub fn cancel(&self) {
        self.0.is_cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.is_cancelled.load(Ordering::Acquire)
    }

    /// Lets edits wait for the request instead of cancelling it. Otherwise, a request about one file
    /// would never end while many edits of others arrive, as it has to start again after each. The
    /// user must not notice that, so keep it short.
    pub fn insist_for(&self, duration: Duration) {
        *self.0.insists_until.lock() = Instant::now().checked_add(duration);
    }

    fn is_insisting(&self) -> bool {
        self.0
            .insists_until
            .lock()
            .is_some_and(|end| Instant::now() < end)
    }
}

thread_local! {
    static CURRENT_REQUEST: RefCell<Option<RequestToken>> = const { RefCell::new(None) };
}

/// Runs a request such that `check_cancelled` also reports the cancellation of `token`. Applies to
/// the calling thread; hand the token on with [`current_request`] when a request spawns work whose
/// parts run for long.
pub fn with_request<Output>(token: &RequestToken, request: impl FnOnce() -> Output) -> Output {
    struct Restore(Option<RequestToken>);

    impl Drop for Restore {
        fn drop(&mut self) {
            CURRENT_REQUEST.with(|current| current.replace(self.0.take()));
        }
    }

    let _restore = Restore(CURRENT_REQUEST.with(|current| current.replace(Some(token.clone()))));
    request()
}

/// The token of the request this thread is working on.
pub fn current_request() -> Option<RequestToken> {
    CURRENT_REQUEST.with(|current| current.borrow().clone())
}

/// Counts the writers which wait for the workspace. Readers hold a lock which the writers need, so
/// as long as there is one, every reader has to give up.
#[derive(Clone, Debug, Default)]
pub(super) struct PendingWrites(Arc<AtomicUsize>);

pub(super) struct PendingWrite<'a>(&'a AtomicUsize);

impl PendingWrites {
    pub fn announce(&self) -> PendingWrite<'_> {
        self.0.fetch_add(1, Ordering::AcqRel);
        PendingWrite(&self.0)
    }

    pub fn check(&self) -> Result<(), Cancelled> {
        let is_edit_waiting = self.0.load(Ordering::Acquire) > 0;
        let is_cancelled = CURRENT_REQUEST.with(|current| match current.borrow().as_ref() {
            Some(request) => request.is_cancelled() || (is_edit_waiting && !request.is_insisting()),
            None => is_edit_waiting,
        });
        if is_cancelled { Err(Cancelled) } else { Ok(()) }
    }
}

impl Drop for PendingWrite<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}
