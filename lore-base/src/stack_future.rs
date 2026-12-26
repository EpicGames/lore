// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A future returned across a crate boundary in place, with its type erased and no heap
//! allocation.
//!
//! A crate that awaits an `async fn` of another crate compiles the future's poll and drop code
//! again, in each of its code generation units that use it, and so does every crate above it that
//! awaits the caller inline. A plain function that returns its future in a [`StackFuture`] stores
//! the future in place, in a buffer exactly its size, beside pointers to its poll and drop
//! functions. Those functions are compiled in the function's crate, where the future's type is
//! known, and a caller polls them through the pointers.
//!
//! The function's buffer size is [`returned_size`] of the function whose future it stores, so the
//! buffer fits the future on every target, profile and feature set.
//!
//! The function is `#[inline(never)]`: inlined into a caller in another crate, it would compile the
//! future's poll and drop functions there again. [`StackFuture::new`] builds the future in the
//! function's return slot. Where the call can unwind, the caller passes a temporary as that slot
//! and copies the value to where it goes next. The function is `extern "C"` where that
//! removes such a copy at its callers in a build that unwinds on a panic: a call to it cannot
//! unwind, and a panic in it aborts the process. A build that aborts on a panic makes no such copy
//! either way. A caller that awaits the returned future in its own state still copies it there
//! once, which a future built inline in the caller avoids, and polls it through a pointer the
//! optimizer cannot inline.

use std::cell::UnsafeCell;
use std::future::Future;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

/// A future of output `T`, of a type erased to a buffer of `N` bytes that holds it in place and
/// pointers to its poll and drop functions.
///
/// The buffer is an [`UnsafeCell`], as the future may hold one: a shared reference to the value
/// leaves the buffer's bytes mutable, so that an operation the future has started can write its
/// pinned state while the value is borrowed.
///
/// [`StackFuture::new`] writes the future into the buffer of the value it returns, with no copy
/// once inlined into a function that returns that value. Polling it calls the future's poll
/// function through the pointer, and dropping it, the future's drop function.
#[repr(C)]
#[must_use = "futures do nothing unless awaited"]
pub struct StackFuture<'a, T, const N: usize> {
    buffer: UnsafeCell<MaybeUninit<[u8; N]>>,
    poll: unsafe fn(*mut u8, &mut Context<'_>) -> Poll<T>,
    drop: unsafe fn(*mut u8),
    /// Gives the type the auto traits and lifetime of a `dyn Future<Output = T> + Send + 'a`,
    /// whatever the future it stores: not `Unpin`, so that only a pinned value is polled, a future
    /// that borrows itself is not moved, and a `&mut` to the value does not claim unique access to
    /// the buffer, which would end those borrows; not `Sync`, `UnwindSafe` or `RefUnwindSafe`;
    /// `Send`, as every stored future is; valid for `'a`.
    future: PhantomData<dyn Future<Output = T> + Send + 'a>,
}

impl<'a, T, const N: usize> StackFuture<'a, T, N> {
    /// Stores `future` in a [`StackFuture`].
    ///
    /// Always inlined, so that the future is built in the buffer of the [`StackFuture`] its caller
    /// returns. A future larger than `N`, or aligned to more than a pointer, fails a build that
    /// generates code; `cargo check` doesn't evaluate the assertions.
    #[inline(always)]
    pub fn new<F: Future<Output = T> + Send + 'a>(future: F) -> Self {
        const {
            assert!(size_of::<F>() <= N, "the future is larger than the buffer");
            assert!(
                align_of::<F>() <= align_of::<Self>(),
                "the future is aligned to more than the buffer"
            );
        }
        let mut stored = MaybeUninit::<Self>::uninit();
        let this = stored.as_mut_ptr();
        // SAFETY: the buffer is the first field of a `repr(C)` struct, so it starts at the
        // struct's address, which is aligned for `F` by the assertion above, and it holds `F` by
        // the size assertion. The function pointers are those of `F`, and every field is written
        // before `assume_init`. `F` outlives `'a`, the lifetime the returned value carries.
        unsafe {
            this.cast::<F>().write(future);
            (&raw mut (*this).poll).write(poll_stored::<F>);
            (&raw mut (*this).drop).write(drop_stored::<F>);
            (&raw mut (*this).future).write(PhantomData);
            stored.assume_init()
        }
    }
}

/// Polls the `F` stored at `future`.
///
/// # Safety
///
/// `future` points to a pinned, live `F`.
unsafe fn poll_stored<F: Future>(future: *mut u8, cx: &mut Context<'_>) -> Poll<F::Output> {
    // SAFETY: the caller passes a pinned, live `F`.
    unsafe { Pin::new_unchecked(&mut *future.cast::<F>()) }.poll(cx)
}

/// Drops the `F` stored at `future`.
///
/// # Safety
///
/// `future` points to a live `F`, which is not used again.
unsafe fn drop_stored<F>(future: *mut u8) {
    // SAFETY: the caller passes a live `F` it does not use again.
    unsafe { future.cast::<F>().drop_in_place() }
}

impl<T, const N: usize> Future for StackFuture<'_, T, N> {
    type Output = T;

    #[inline]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        // SAFETY: nothing is moved out of `self`, and the future stays pinned with it. The buffer's
        // address is taken without a reference to the buffer, and the `&mut` to `self` is to a type
        // that is not `Unpin`, which rustc does not treat as unique, so a future that borrows itself
        // keeps its borrows. `poll` is the poll function of the future `new` stored in the buffer, which
        // stays live until `drop`.
        unsafe {
            let this = self.get_unchecked_mut();
            (this.poll)(UnsafeCell::raw_get(&raw mut this.buffer).cast(), cx)
        }
    }
}

impl<T, const N: usize> Drop for StackFuture<'_, T, N> {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: `drop` is the drop function of the future `new` stored in the buffer, which is
        // live and is not used again. The buffer's address is taken as in `poll`, so the future's
        // borrows of itself stay valid while it drops.
        unsafe { (self.drop)(UnsafeCell::raw_get(&raw mut self.buffer).cast()) }
    }
}

/// A function of the arguments `Args`, at most 13 of them, that returns `R`.
pub trait Returns<Args, R> {}

macro_rules! impl_returns {
    ($($arg:ident),*) => {
        impl<Func, R, $($arg),*> Returns<($($arg,)*), R> for Func where Func: FnOnce($($arg),*) -> R {}
    };
}

impl_returns!();
impl_returns!(A);
impl_returns!(A, B);
impl_returns!(A, B, C);
impl_returns!(A, B, C, D);
impl_returns!(A, B, C, D, E);
impl_returns!(A, B, C, D, E, F);
impl_returns!(A, B, C, D, E, F, G);
impl_returns!(A, B, C, D, E, F, G, H);
impl_returns!(A, B, C, D, E, F, G, H, I);
impl_returns!(A, B, C, D, E, F, G, H, I, J);
impl_returns!(A, B, C, D, E, F, G, H, I, J, K);
impl_returns!(A, B, C, D, E, F, G, H, I, J, K, L);
impl_returns!(A, B, C, D, E, F, G, H, I, J, K, L, M);

/// The size of the value `function` returns: for a function that returns a future, the size of
/// the [`StackFuture`] buffer that holds it.
pub const fn returned_size<Func: Returns<Args, R>, Args, R>(_function: &Func) -> usize {
    size_of::<R>()
}
