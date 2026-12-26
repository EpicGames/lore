// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A future run with a task-local value set, as tokio's `LocalKey::scope` runs it, through one
//! `TaskLocalFuture` type per task-local and output.
//!
//! `LocalKey::scope` returns a `TaskLocalFuture` of the future's own type, so each crate compiles
//! tokio's scope machinery once for each future it scopes, and the compiler places every one of
//! those copies in the same codegen unit, which then takes the longest to compile. [`scope`]
//! returns a [`Scoped`] future, which polls and drops its future through `dyn` calls in a
//! `TaskLocalFuture` built for that call alone. That `TaskLocalFuture` type depends only on the
//! task-local's type and the output, so the machinery is compiled once for each of them.
//!
//! A [`Scoped`] future behaves as the `TaskLocalFuture` would: its future is polled, dropped once
//! it completes, and dropped before it completes, with the value set, and the value is dropped
//! with the [`Scoped`] future. After a poll that unwinds, the value is gone, so the future is
//! dropped without it.

use std::future::Future;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use pin_project::pin_project;
use pin_project::pinned_drop;
use tokio::task::LocalKey;

/// `future`, run with `value` set in `key`, as `key.scope(value, future)` runs it.
pub fn scope<T: 'static, F: Future>(
    key: &'static LocalKey<T>,
    value: T,
    future: F,
) -> Scoped<T, F> {
    Scoped {
        key,
        value: Some(value),
        future: Some(future),
    }
}

/// The future [`scope`] returns.
#[pin_project(PinnedDrop)]
#[must_use = "futures do nothing unless awaited"]
pub struct Scoped<T: 'static, F> {
    key: &'static LocalKey<T>,
    /// Out of the struct only while a poll runs, in the `TaskLocalFuture` that poll builds, which
    /// drops it where the poll unwinds.
    value: Option<T>,
    #[pin]
    future: Option<F>,
}

impl<T: 'static, F: Future> Future for Scoped<T, F> {
    type Output = F::Output;

    #[track_caller]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let this = self.project();
        poll_scoped(*this.key, this.value, this.future, cx)
    }
}

#[pinned_drop]
impl<T: 'static, F> PinnedDrop for Scoped<T, F> {
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        if std::mem::needs_drop::<F>()
            && this.future.is_some()
            && let Some(value) = this.value.take()
        {
            drop_scoped(*this.key, value, this.future);
        }
    }
}

/// A future polled to its end in a scope: its `Option` is set to `None` once it completes.
trait PollToEnd<O> {
    /// Polls the future, and drops it once it completes. Panics once it has completed.
    fn poll_to_end(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<O>;
}

impl<F: Future> PollToEnd<F::Output> for Option<F> {
    fn poll_to_end(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let Some(future) = self.as_mut().as_pin_mut() else {
            panic!("`Scoped` polled after completion");
        };
        let poll = future.poll(cx);
        if poll.is_ready() {
            self.set(None);
        }
        poll
    }
}

/// A future of any output, dropped in a scope.
trait End {
    /// Drops the future, if it has not completed.
    fn end(self: Pin<&mut Self>);
}

impl<F> End for Option<F> {
    fn end(mut self: Pin<&mut Self>) {
        self.set(None);
    }
}

/// Polls the future it points to, through the `TaskLocalFuture` a poll of [`Scoped`] builds.
struct PollErased<'a, O>(Pin<&'a mut (dyn PollToEnd<O> + 'a)>);

impl<O> Future for PollErased<'_, O> {
    type Output = O;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<O> {
        self.0.as_mut().poll_to_end(cx)
    }
}

/// Drops the future it points to when dropped, as the `TaskLocalFuture` a drop of [`Scoped`]
/// builds drops it, with the value set.
struct DropErased<'a>(Pin<&'a mut (dyn End + 'a)>);

impl Future for DropErased<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        Poll::Ready(())
    }
}

impl Drop for DropErased<'_> {
    fn drop(&mut self) {
        self.0.as_mut().end();
    }
}

/// One poll of a [`Scoped`] future, generic over the task-local's type and the output alone.
#[inline(never)]
#[track_caller]
fn poll_scoped<T: 'static, O>(
    key: &'static LocalKey<T>,
    value: &mut Option<T>,
    future: Pin<&mut dyn PollToEnd<O>>,
    cx: &mut Context<'_>,
) -> Poll<O> {
    let Some(taken) = value.take() else {
        panic!("`Scoped` polled after a poll that unwound");
    };
    let mut scoped = std::pin::pin!(key.scope(taken, PollErased(future)));
    let poll = scoped.as_mut().poll(cx);
    *value = scoped.as_mut().take_value();
    poll
}

/// Drops the future of a [`Scoped`] future with `value` set, as a `TaskLocalFuture` drops its
/// future: where the value cannot be set, the future is dropped without it.
#[inline(never)]
fn drop_scoped<T: 'static>(key: &'static LocalKey<T>, value: T, future: Pin<&mut dyn End>) {
    drop(key.scope(value, DropErased(future)));
}
