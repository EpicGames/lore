// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Polling and dropping a future stored in a [`StackFuture`].
//!
//! The library's tests run on its own allocator, which Miri cannot call, so Miri runs these tests in
//! a crate of their own: `lore-base/src/stack_future.rs` as its library and this file as its test,
//! with `cargo +nightly miri test`.

use std::cell::Cell;
use std::hint::black_box;
use std::marker::PhantomPinned;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::pin::Pin;
use std::ptr::null_mut;
use std::sync::Arc;
use std::sync::atomic::AtomicPtr;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;

use lore_base::stack_future::StackFuture;
use lore_base::stack_future::returned_size;

/// Counts its drops in the shared counter.
struct Guard(Arc<AtomicUsize>);

impl Drop for Guard {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// Pending on its first poll, which wakes its task, and ready on the next.
#[derive(Default)]
struct YieldOnce(bool);

impl Future for YieldOnce {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            return Poll::Ready(());
        }
        self.0 = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

/// A future that holds `guard` across one pending poll, then returns `value`.
async fn holding(guard: Guard, value: u64) -> u64 {
    YieldOnce::default().await;
    drop(guard);
    value
}

/// A future that holds `guard` across one pending poll, then panics.
async fn panicking(guard: Guard) -> u64 {
    let _guard = guard;
    YieldOnce::default().await;
    panic!("the stored future panics");
}

/// The buffer size of the futures the tests store, larger than each of them.
const BUFFER: usize = 256;

/// A future that holds a borrow of its own local across two pending polls, then returns the sum the
/// borrow wrote.
async fn borrowing_itself() -> u64 {
    let mut buffer = [0u8; 64];
    let borrowed = &mut buffer;
    YieldOnce::default().await;
    borrowed[0] = 3;
    YieldOnce::default().await;
    borrowed[1] = 4;
    u64::from(buffer[0] + buffer[1])
}

fn stored<F: Future<Output = u64> + Send + 'static>(
    future: F,
) -> StackFuture<'static, u64, BUFFER> {
    StackFuture::new(future)
}

fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

#[test]
fn polls_the_stored_future_to_its_output() {
    let drops = Arc::new(AtomicUsize::new(0));
    let mut future = std::pin::pin!(stored(holding(Guard(drops.clone()), 7)));
    assert_eq!(poll_once(future.as_mut()), Poll::Pending);
    assert_eq!(poll_once(future.as_mut()), Poll::Ready(7));
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn awaits_the_stored_future() {
    let drops = Arc::new(AtomicUsize::new(0));
    assert_eq!(stored(holding(Guard(drops.clone()), 11)).await, 11);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[test]
fn drops_the_stored_future_never_polled() {
    let drops = Arc::new(AtomicUsize::new(0));
    let future = stored(holding(Guard(drops.clone()), 1));
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    drop(future);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[test]
fn drops_the_stored_future_before_completion() {
    let drops = Arc::new(AtomicUsize::new(0));
    let mut future = Box::pin(stored(holding(Guard(drops.clone()), 1)));
    assert_eq!(poll_once(future.as_mut()), Poll::Pending);
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    drop(future);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[test]
fn drops_the_stored_future_once_after_completion() {
    let drops = Arc::new(AtomicUsize::new(0));
    let mut future = Box::pin(stored(holding(Guard(drops.clone()), 1)));
    assert_eq!(poll_once(future.as_mut()), Poll::Pending);
    assert_eq!(poll_once(future.as_mut()), Poll::Ready(1));
    drop(future);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[test]
fn propagates_a_panic_of_the_stored_future_and_drops_it_once() {
    let drops = Arc::new(AtomicUsize::new(0));
    let mut future = Box::pin(stored(panicking(Guard(drops.clone()))));
    assert_eq!(poll_once(future.as_mut()), Poll::Pending);
    let polled = catch_unwind(AssertUnwindSafe(|| poll_once(future.as_mut())));
    assert!(polled.is_err());
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    drop(future);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

/// A pointer to the buffer that ends the future's borrows of itself is undefined behaviour, which
/// Miri reports in this test and a plain run does not.
#[test]
fn polls_a_stored_future_that_borrows_itself() {
    let mut future = std::pin::pin!(stored(borrowing_itself()));
    assert_eq!(poll_once(future.as_mut()), Poll::Pending);
    assert_eq!(poll_once(future.as_mut()), Poll::Pending);
    assert_eq!(poll_once(future.as_mut()), Poll::Ready(7));
}

/// The address of a [`ReceivingInline`]'s cell, which an operation in flight writes its result to.
type Registration = AtomicPtr<Cell<Option<u64>>>;

/// A future that receives its output in a cell it holds inline: pending until an operation in
/// flight writes the cell, whose pinned address its first poll registers.
struct ReceivingInline {
    received: Cell<Option<u64>>,
    registration: Arc<Registration>,
    _pinned: PhantomPinned,
}

impl ReceivingInline {
    fn new(registration: Arc<Registration>) -> Self {
        Self {
            received: Cell::new(None),
            registration,
            _pinned: PhantomPinned,
        }
    }
}

impl Future for ReceivingInline {
    type Output = u64;

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<u64> {
        if let Some(value) = self.received.take() {
            return Poll::Ready(value);
        }
        self.registration
            .store(self.received.as_ptr().cast(), Ordering::SeqCst);
        Poll::Pending
    }
}

/// Writes `value` to the cell `registration` holds the address of, as an operation in flight
/// completes.
fn complete(registration: &Registration, value: u64) {
    let received = registration.load(Ordering::SeqCst);
    // SAFETY: the registered future stays pinned and live until it completes, which it does only
    // once the cell holds a value.
    unsafe { (*received).set(Some(value)) }
}

/// Completes the operation `registration` holds with `value` while `future` is borrowed.
fn complete_while_borrowed(
    future: &StackFuture<'static, u64, BUFFER>,
    registration: &Registration,
    value: u64,
) {
    complete(registration, value);
    black_box(future);
}

/// A shared reference to the wrapper that froze the buffer would make the operation's write
/// undefined behaviour, which Miri reports in this test and a plain run does not.
#[test]
fn an_operation_in_flight_writes_the_stored_future_while_it_is_borrowed() {
    let registration = Arc::new(Registration::new(null_mut()));
    let mut future = Box::pin(stored(ReceivingInline::new(registration.clone())));
    assert_eq!(poll_once(future.as_mut()), Poll::Pending);
    complete_while_borrowed(future.as_ref().get_ref(), &registration, 9);
    assert_eq!(poll_once(future.as_mut()), Poll::Ready(9));
}

/// Implemented twice for a type that is `Unpin`, so that naming it for such a type is ambiguous
/// and fails to compile.
trait NotUnpin<Which> {
    fn holds() {}
}

impl<T: ?Sized> NotUnpin<()> for T {}

impl<T: ?Sized + Unpin> NotUnpin<u8> for T {}

/// Implemented twice for a type that is `Sync`, as [`NotUnpin`] is for `Unpin`.
trait NotSync<Which> {
    fn holds() {}
}

impl<T: ?Sized> NotSync<()> for T {}

impl<T: ?Sized + Sync> NotSync<u8> for T {}

/// A [`StackFuture`] that were `Unpin` would let safe code move a future that borrows itself.
#[test]
fn is_neither_unpin_nor_sync() {
    <StackFuture<'static, (), 8> as NotUnpin<_>>::holds();
    <StackFuture<'static, (), 8> as NotSync<_>>::holds();
}

#[test]
fn returned_size_is_the_size_of_the_returned_future() {
    assert_eq!(
        returned_size(&holding),
        size_of_val(&holding(Guard(Arc::default()), 0))
    );
    assert_eq!(
        returned_size(&borrowing_itself),
        size_of_val(&borrowing_itself())
    );
}

/// A buffer exactly the size of the future it stores, so the poll and drop pointers follow the
/// future's last byte.
#[test]
fn polls_and_drops_a_future_in_a_buffer_its_exact_size() {
    let drops = Arc::new(AtomicUsize::new(0));
    let mut future: Pin<Box<StackFuture<'static, u64, { returned_size(&holding) }>>> =
        Box::pin(StackFuture::new(holding(Guard(drops.clone()), 5)));
    assert_eq!(poll_once(future.as_mut()), Poll::Pending);
    assert_eq!(poll_once(future.as_mut()), Poll::Ready(5));
    drop(future);
    assert_eq!(drops.load(Ordering::SeqCst), 1);

    let mut future: Pin<Box<StackFuture<'static, u64, { returned_size(&borrowing_itself) }>>> =
        Box::pin(StackFuture::new(borrowing_itself()));
    assert_eq!(poll_once(future.as_mut()), Poll::Pending);
    assert_eq!(poll_once(future.as_mut()), Poll::Pending);
    assert_eq!(poll_once(future.as_mut()), Poll::Ready(7));
}
