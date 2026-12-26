// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The cancellation of the call a task serves, which the code it runs checks to stop early.
//!
//! The cancellation is carried on the call's [`LORE_CONTEXT`] value, whose type the crate that
//! defines it names. That crate registers how to find the cancellation in it with
//! [`find_context_cancellation_with`].
use std::any::Any;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;
use std::sync::atomic::fence;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use pin_project::pin_project;
use tokio::sync::Notify;
use tokio::sync::futures::OwnedNotified;
use tokio_util::sync::CancellationToken;
use tokio_util::sync::WaitForCancellationFutureOwned;

use crate::error::Cancelled;
use crate::runtime::LORE_CONTEXT;

/// Finds the cancellation a [`LORE_CONTEXT`] value carries.
pub type ContextCancellation = fn(&(dyn Any + Send + Sync)) -> Option<&Cancellation>;

static CONTEXT_CANCELLATION: OnceLock<ContextCancellation> = OnceLock::new();

/// Sets how the current call's cancellation is found in a [`LORE_CONTEXT`] value, for the crate
/// that defines the value: this crate propagates the context without knowing its type.
pub fn find_context_cancellation_with(find: ContextCancellation) {
    CONTEXT_CANCELLATION.get_or_init(|| find);
}

/// Calls `read` with the cancellation of the call the current task serves, if anything can cancel
/// it.
fn with_current<T>(read: impl FnOnce(&Cancellation) -> T) -> Option<T> {
    let find = CONTEXT_CANCELLATION.get()?;
    LORE_CONTEXT
        .try_with(|context| find(context.as_ref()).map(read))
        .ok()
        .flatten()
}

/// Fails once the current call has been cancelled.
///
/// Call it only where returning leaves no partial write behind: before an operation's first
/// write, or between steps of read-only work. Never call it after a write that later steps must
/// follow up, such as storing a branch's latest revision, which a notification has to report. A
/// task inherits its spawner's context, so this also holds for code a spawned task runs.
///
/// Under a [`no_cancel`] guard it passes.
#[cfg_attr(feature = "test-util", track_caller)]
pub fn check_cancelled() -> Result<(), Cancelled> {
    #[cfg(feature = "test-util")]
    let site = std::panic::Location::caller();
    let stops = with_current(|cancellation| {
        #[cfg(feature = "test-util")]
        test_util::at_check(cancellation, site);
        cancellation.stops()
    });
    if stops.unwrap_or(false) {
        Err(Cancelled)
    } else {
        Ok(())
    }
}

/// The current call's cancellation, looked up once for a loop that checks it at every step.
#[derive(Clone, Debug, Default)]
pub struct CancellationCheck(Option<Cancellation>);

impl CancellationCheck {
    /// The cancellation of the call the current task serves. Nothing cancels it outside a call.
    pub fn current() -> Self {
        Self(current_cancellation())
    }

    /// Fails once the call has been cancelled, under the same rules as [`check_cancelled`].
    #[cfg_attr(feature = "test-util", track_caller)]
    pub fn check(&self) -> Result<(), Cancelled> {
        let Some(cancellation) = &self.0 else {
            return Ok(());
        };
        #[cfg(feature = "test-util")]
        test_util::at_check(cancellation, std::panic::Location::caller());
        if cancellation.stops() {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }
}

/// The current call's cancellation, if anything can cancel it.
pub fn current_cancellation() -> Option<Cancellation> {
    with_current(Cancellation::clone)
}

/// Marks the work of the current call as taking no cancel until the returned guard is dropped.
///
/// Every check of the call made after the guard is taken passes while it lives, in shared code
/// and in the tasks spawned under the guard included, and every wait for its cancellation goes on
/// waiting. Guards nest: the call takes a
/// cancel again once each has been dropped. Outside a call that anything can cancel, the guard
/// does nothing.
pub fn no_cancel() -> NoCancel {
    NoCancel(current_cancellation().inspect(|cancellation| {
        cancellation.0.held.fetch_add(1, Ordering::Relaxed);
    }))
}

/// Keeps the work of a call from taking a cancel while it lives. See [`no_cancel`].
#[must_use = "the work takes a cancel again once the guard is dropped"]
#[derive(Debug)]
pub struct NoCancel(Option<Cancellation>);

impl Drop for NoCancel {
    fn drop(&mut self) {
        if let Some(cancellation) = &self.0
            && cancellation.0.held.fetch_sub(1, Ordering::SeqCst) == 1
        {
            fence(Ordering::SeqCst);
            if let Some(released) = cancellation.0.released.get() {
                released.notify_waiters();
            }
        }
    }
}

/// Whether a call has been cancelled, and a way to wait until it is.
///
/// A check reads the count of [`no_cancel`] guards held on the cancellation, then one atomic flag
/// per level: the call's own and those of the cancellations it was made a child of, and takes no
/// lock. A guard applies to the cancellation it was taken on, not to its children. Code that waits
/// for cancellation rather than polling for it waits on a token, made by the first wait, as most
/// calls never wait. Cloning it shares the same cancellation.
#[derive(Clone, Debug, Default)]
pub struct Cancellation(Arc<CancellationNode>);

#[derive(Debug, Default)]
struct CancellationNode {
    cancelled: AtomicBool,
    /// The [`NoCancel`] guards held on this cancellation.
    held: AtomicU32,
    /// Woken when the last [`NoCancel`] guard held on this cancellation is dropped. Made by the
    /// first wait that finds a guard held, as waits under a guard are rare.
    released: OnceLock<Arc<Notify>>,
    parent: Option<Arc<CancellationNode>>,
    /// Cancelled along with `cancelled` once it exists. A child's is a child of its parent's.
    token: OnceLock<CancellationToken>,
}

impl CancellationNode {
    fn token(&self) -> &CancellationToken {
        let token = self.token.get_or_init(|| match &self.parent {
            Some(parent) => parent.token().child_token(),
            None => CancellationToken::new(),
        });
        // A cancel that ran before the token existed found no token to cancel. The fence pairs
        // with the one in `cancel`, so one of the two sees the other's write.
        fence(Ordering::SeqCst);
        if self.cancelled.load(Ordering::Relaxed) {
            token.cancel();
        }
        token
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
            || self
                .parent
                .as_deref()
                .is_some_and(CancellationNode::is_cancelled)
    }
}

impl Cancellation {
    /// A cancellation that nothing has cancelled.
    pub fn new() -> Self {
        Self::default()
    }

    /// A cancellation that is cancelled along with this one, and can also be cancelled alone.
    pub fn child(&self) -> Self {
        Self(Arc::new(CancellationNode {
            parent: Some(self.0.clone()),
            ..CancellationNode::default()
        }))
    }

    /// Cancels this, and with it every cancellation that is a child of it.
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        if let Some(token) = self.0.token.get() {
            token.cancel();
        }
    }

    /// Whether this or a cancellation it is a child of has been cancelled, under a [`no_cancel`]
    /// guard or not.
    pub fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }

    /// Whether this cancellation has been cancelled itself, not through a cancellation it is a
    /// child of.
    pub fn is_cancelled_itself(&self) -> bool {
        self.0.cancelled.load(Ordering::Relaxed)
    }

    /// Whether a check of this cancellation fails: it is cancelled, and no [`no_cancel`] guard is
    /// held on it.
    fn stops(&self) -> bool {
        self.0.held.load(Ordering::Relaxed) == 0 && self.0.is_cancelled()
    }

    /// A token cancelled along with this cancellation, whether or not a [`no_cancel`] guard is
    /// held on it, and that can also be cancelled alone.
    pub fn child_token(&self) -> CancellationToken {
        self.0.token().child_token()
    }

    /// Resolves once this is cancelled and no [`no_cancel`] guard is held on it.
    #[cfg_attr(feature = "test-util", track_caller)]
    pub fn cancelled(&self) -> CancellationWait {
        #[cfg(feature = "test-util")]
        test_util::at_check(self, std::panic::Location::caller());
        self.wait()
    }

    /// [`Self::cancelled`], counted by no sweep.
    fn wait(&self) -> CancellationWait {
        CancellationWait {
            cancellation: self.clone(),
            token: self.0.token().clone().cancelled_owned(),
            fired: false,
            released: None,
        }
    }

    /// Cancels this when the returned guard is dropped.
    pub fn cancel_on_drop(self) -> CancelOnDrop {
        CancelOnDrop(self)
    }
}

/// The future of [`Cancellation::cancelled`].
#[pin_project]
pub struct CancellationWait {
    cancellation: Cancellation,
    #[pin]
    token: WaitForCancellationFutureOwned,
    /// Whether `token` has resolved.
    fired: bool,
    /// The wait for the last [`NoCancel`] guard to be dropped, once `token` has resolved while one
    /// was held. Boxed, as only a wait under a guard makes it.
    released: Option<Pin<Box<OwnedNotified>>>,
}

impl Future for CancellationWait {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.project();
        if !*this.fired {
            ready!(this.token.poll(cx));
            *this.fired = true;
        }
        loop {
            if let Some(released) = this.released.as_mut() {
                ready!(released.as_mut().poll(cx));
                *this.released = None;
            }
            let node = &this.cancellation.0;
            if node.held.load(Ordering::SeqCst) == 0 {
                return Poll::Ready(());
            }
            let released = node.released.get_or_init(Arc::default).clone();
            fence(Ordering::SeqCst);
            let mut released = Box::pin(released.notified_owned());
            released.as_mut().enable();
            *this.released = Some(released);
            if node.held.load(Ordering::SeqCst) == 0 {
                return Poll::Ready(());
            }
        }
    }
}

/// Runs `wait` until it ends or the current call is cancelled, whichever comes first: `wait`'s
/// output, or `Cancelled`.
///
/// `wait` is polled first, so a wait that is ready costs no lookup and no allocation, and a wait
/// that is ready at its first poll, together with the cancel, ends with its output. Only once `wait` is pending is the
/// call's cancellation looked up, once. While the task has spent its budget of the runtime, a
/// pending `wait` can be one that is ready, as a free tokio lock then is: it is polled again once
/// the task has budget, before the lookup. Outside a call that anything can cancel, this waits for
/// `wait` alone. Otherwise it also waits for the cancellation, as [`Cancellation::cancelled`]
/// does, in one allocation of its own beside the token a call's first wait makes, so a
/// [`no_cancel`] guard holds the cancel back. Dropping
/// `wait` at a cancel must leave nothing part way.
#[cfg_attr(feature = "test-util", track_caller)]
pub fn unless_cancelled<F: Future>(wait: F) -> UnlessCancelled<F> {
    UnlessCancelled {
        wait,
        cancellation: Lookup::NotYet,
        #[cfg(feature = "test-util")]
        site: std::panic::Location::caller(),
    }
}

/// The future of [`unless_cancelled`].
#[pin_project]
pub struct UnlessCancelled<F> {
    #[pin]
    wait: F,
    cancellation: Lookup,
    /// Where the wait was made, counted by a sweep once the wait is pending. Test builds only.
    #[cfg(feature = "test-util")]
    site: &'static std::panic::Location<'static>,
}

/// The cancellation an [`UnlessCancelled`] waits for beside its wait.
enum Lookup {
    /// Not looked up, as the wait has not been pending while the task had budget.
    NotYet,
    /// Nothing can cancel the call.
    Uncancellable,
    /// Boxed, as only a wait of a call that something can cancel makes it.
    Waiting(Pin<Box<CancellationWait>>),
}

impl<F: Future> Future for UnlessCancelled<F> {
    type Output = Result<F::Output, Cancelled>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        if let Poll::Ready(output) = this.wait.poll(cx) {
            return Poll::Ready(Ok(output));
        }
        if matches!(this.cancellation, Lookup::NotYet) {
            let _ = ready!(tokio::task::coop::poll_proceed(cx));
            *this.cancellation = match with_current(|cancellation| {
                #[cfg(feature = "test-util")]
                test_util::at_check(cancellation, this.site);
                Box::pin(cancellation.wait())
            }) {
                Some(waiting) => Lookup::Waiting(waiting),
                None => Lookup::Uncancellable,
            };
        }
        match this.cancellation {
            Lookup::Waiting(waiting) => waiting.as_mut().poll(cx).map(|()| Err(Cancelled)),
            Lookup::NotYet | Lookup::Uncancellable => Poll::Pending,
        }
    }
}

/// Cancels its [`Cancellation`] when dropped.
#[derive(Debug)]
pub struct CancelOnDrop(Cancellation);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Helpers for the tests that cancel a call: a context that carries its cancellation, and a sweep
/// over the places it can stop.
#[cfg(feature = "test-util")]
pub mod test_util {
    use std::any::Any;
    use std::panic::Location;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use parking_lot::Mutex;

    use super::Cancellation;
    use super::find_context_cancellation_with;
    use crate::runtime::LORE_CONTEXT;

    /// The context of a call that `0` cancels.
    struct Call(Cancellation);

    /// Runs `work` as the call `cancellation` cancels, in a context of this module for the tests of
    /// a crate that defines no context of its own.
    ///
    /// It registers that context with [`find_context_cancellation_with`], whose first registration
    /// in a process stays, so it is not for the tests of a crate that registers a context of its
    /// own.
    pub fn on_call<F: Future>(
        cancellation: &Cancellation,
        work: F,
    ) -> impl Future<Output = F::Output> {
        register_call();
        crate::task_local::scope(&LORE_CONTEXT, Arc::new(Call(cancellation.clone())), work)
    }

    /// [`cancelled_at_its_first_wait_in`] the context of [`on_call`], which it registers as
    /// [`on_call`] does.
    pub fn cancelled_at_its_first_wait<F: Future>(
        work: F,
    ) -> impl Future<Output = (F::Output, Vec<&'static Location<'static>>)> {
        register_call();
        cancelled_at_its_first_wait_in(|cancellation| Arc::new(Call(cancellation)), work)
    }

    /// Runs `work` in the context `context` makes from the call's own cancellation, with a sweep
    /// that cancels it at its first check or wait that waits, and returns its output with where the
    /// sweep counted a check or wait. It panics where `work` runs past ten seconds.
    ///
    /// The context's type must be the one registered with [`find_context_cancellation_with`], or
    /// the sweep counts nothing and nothing cancels `work`.
    pub async fn cancelled_at_its_first_wait_in<C: Any + Send + Sync, F: Future>(
        context: impl FnOnce(Cancellation) -> Arc<C>,
        work: F,
    ) -> (F::Output, Vec<&'static Location<'static>>) {
        let cancellation = Cancellation::new();
        let sweep = start_sweep(&cancellation, 1);
        let output = tokio::time::timeout(
            Duration::from_secs(10),
            crate::task_local::scope(&LORE_CONTEXT, context(cancellation), work),
        )
        .await
        .expect("the cancel ends the wait");
        end_sweep(&sweep);
        (output, sweep.sites())
    }

    /// Registers [`Call`] as the context that carries a call's cancellation.
    fn register_call() {
        find_context_cancellation_with(|context| {
            context.downcast_ref::<Call>().map(|call| &call.0)
        });
    }

    /// Counts every check and every cancellable wait of the calls whose cancellation descends from
    /// `within`, and at the check or wait it was started to stop at calls `at_stop` with the
    /// cancellation of the call it belongs to, which [`start_sweep`], [`start_sweep_at`] and
    /// [`start_sweep_at_hit`] cancel, so every other task of the call sees the cancel as it would
    /// in production.
    pub struct Sweep {
        within: Cancellation,
        stop: Stop,
        at_stop: Box<dyn Fn(&Cancellation) + Send + Sync>,
        seen: AtomicUsize,
        /// How many checks and waits were made at the site of a [`Stop::At`].
        aimed_hits: AtomicUsize,
        sites: Mutex<Vec<&'static Location<'static>>>,
        stopped_at: Mutex<Option<&'static Location<'static>>>,
    }

    impl Sweep {
        /// Where each check and wait counted so far was made, in the order counted.
        pub fn sites(&self) -> Vec<&'static Location<'static>> {
            self.sites.lock().clone()
        }

        /// Where the sweep cancelled the call, `None` where the call made no check or wait it stops
        /// at.
        pub fn stopped_at(&self) -> Option<&'static Location<'static>> {
            *self.stopped_at.lock()
        }

        /// Records the stop at `site`, answering whether the sweep had not stopped before.
        fn stop_once_at(&self, site: &'static Location<'static>) -> bool {
            let mut stopped_at = self.stopped_at.lock();
            stopped_at.is_none() && stopped_at.replace(site).is_none()
        }
    }

    /// The check or wait a [`Sweep`] stops at.
    enum Stop {
        /// The one counted in this position, from one; zero names none.
        Counted(usize),
        /// The one made at `site` in position `hit` among those made there, from one.
        At {
            site: &'static Location<'static>,
            hit: usize,
        },
    }

    /// The sweeps that run, each over calls of its own.
    static SWEEPS: Mutex<Vec<Arc<Sweep>>> = Mutex::new(Vec::new());

    /// How many sweeps run, read before [`SWEEPS`]' lock so a check outside a sweep takes none.
    static SWEEPING: AtomicUsize = AtomicUsize::new(0);

    /// Starts a sweep over the calls whose cancellation descends from `within`, which cancels at
    /// the `stop_at`th check or wait, and only counts where `stop_at` is zero. Sweeps over calls
    /// of different cancellations run side by side.
    pub fn start_sweep(within: &Cancellation, stop_at: usize) -> Arc<Sweep> {
        start_sweep_with(within, stop_at, Cancellation::cancel)
    }

    /// [`start_sweep`], cancelling at the first check or wait made at `site` in place of the
    /// `stop_at`th, however many come before it.
    pub fn start_sweep_at(within: &Cancellation, site: &'static Location<'static>) -> Arc<Sweep> {
        start_sweep_at_hit(within, site, 1)
    }

    /// [`start_sweep_at`], cancelling at the `hit`th check or wait made at `site`, from one.
    pub fn start_sweep_at_hit(
        within: &Cancellation,
        site: &'static Location<'static>,
        hit: usize,
    ) -> Arc<Sweep> {
        register(
            within,
            Stop::At { site, hit },
            Box::new(Cancellation::cancel),
        )
    }

    /// [`start_sweep`], calling `at_stop` with the call's cancellation at the `stop_at`th check or
    /// wait in place of cancelling it. The check or wait goes on once `at_stop` returns.
    pub fn start_sweep_with(
        within: &Cancellation,
        stop_at: usize,
        at_stop: impl Fn(&Cancellation) + Send + Sync + 'static,
    ) -> Arc<Sweep> {
        register(within, Stop::Counted(stop_at), Box::new(at_stop))
    }

    /// Starts a sweep over the calls whose cancellation descends from `within`, which calls
    /// `at_stop` at `stop`.
    fn register(
        within: &Cancellation,
        stop: Stop,
        at_stop: Box<dyn Fn(&Cancellation) + Send + Sync>,
    ) -> Arc<Sweep> {
        let sweep = Arc::new(Sweep {
            within: within.clone(),
            stop,
            at_stop,
            seen: AtomicUsize::new(0),
            aimed_hits: AtomicUsize::new(0),
            sites: Mutex::default(),
            stopped_at: Mutex::default(),
        });
        SWEEPS.lock().push(sweep.clone());
        SWEEPING.fetch_add(1, Ordering::Release);
        sweep
    }

    /// Ends `sweep`, after which it counts no check.
    pub fn end_sweep(sweep: &Arc<Sweep>) {
        let mut sweeps = SWEEPS.lock();
        if let Some(index) = sweeps
            .iter()
            .position(|running| Arc::ptr_eq(running, sweep))
        {
            sweeps.swap_remove(index);
            SWEEPING.fetch_sub(1, Ordering::Release);
        }
    }

    /// Counts a check or wait at `site` of `cancellation`, and calls the sweep's `at_stop` with it
    /// where it is the one the sweep stops at.
    pub(crate) fn at_check(cancellation: &Cancellation, site: &'static Location<'static>) {
        if SWEEPING.load(Ordering::Acquire) == 0 {
            return;
        }
        let Some(sweep) = SWEEPS
            .lock()
            .iter()
            .find(|sweep| descends_from(cancellation, &sweep.within))
            .cloned()
        else {
            return;
        };
        sweep.sites.lock().push(site);
        let seen = sweep.seen.fetch_add(1, Ordering::Relaxed) + 1;
        let aimed = match sweep.stop {
            Stop::Counted(stop_at) => seen == stop_at,
            Stop::At { site: aimed, hit } => {
                *aimed == *site && sweep.aimed_hits.fetch_add(1, Ordering::Relaxed) + 1 == hit
            }
        };
        if aimed && sweep.stop_once_at(site) {
            (sweep.at_stop)(cancellation);
        }
    }

    /// Whether `cancellation` is `ancestor` or a child of it, at any depth.
    fn descends_from(cancellation: &Cancellation, ancestor: &Cancellation) -> bool {
        let mut node = Some(&cancellation.0);
        while let Some(current) = node {
            if Arc::ptr_eq(current, &ancestor.0) {
                return true;
            }
            node = current.parent.as_ref();
        }
        false
    }
}
