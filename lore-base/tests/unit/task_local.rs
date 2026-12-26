// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Running a future with a task-local value set through [`scope`].

use std::pin::Pin;
use std::pin::pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;

use lore_base::task_local::scope;

tokio::task_local! {
    static VALUE: Arc<u32>;
}

/// What each step of a test saw of `VALUE`, in order.
type Seen = Arc<Mutex<Vec<(&'static str, Option<u32>)>>>;

fn record(seen: &Seen, step: &'static str) {
    let value = VALUE.try_with(|value| **value).ok();
    seen.lock().unwrap().push((step, value));
}

/// Records `VALUE` when dropped.
struct DropProbe(Seen);

impl Drop for DropProbe {
    fn drop(&mut self) {
        record(&self.0, "drop");
    }
}

/// Pending on its first poll, which wakes its task, and ready on the next. Records `VALUE` at
/// each poll, and holds a [`DropProbe`].
struct YieldOnce {
    polled: bool,
    probe: DropProbe,
}

impl YieldOnce {
    fn new(seen: &Seen) -> Self {
        Self {
            polled: false,
            probe: DropProbe(seen.clone()),
        }
    }
}

impl Future for YieldOnce {
    type Output = u32;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<u32> {
        record(&self.probe.0, "poll");
        if self.polled {
            return Poll::Ready(7);
        }
        self.polled = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

#[test]
fn polls_and_drops_the_completed_future_with_the_value_set() {
    let seen = Seen::default();
    let value = Arc::new(3);
    let mut scoped = pin!(scope(&VALUE, value.clone(), YieldOnce::new(&seen)));
    let mut cx = Context::from_waker(Waker::noop());

    assert!(scoped.as_mut().poll(&mut cx).is_pending());
    assert_eq!(VALUE.try_with(|value| **value).ok(), None);
    assert_eq!(scoped.as_mut().poll(&mut cx), Poll::Ready(7));
    assert_eq!(
        *seen.lock().unwrap(),
        [("poll", Some(3)), ("poll", Some(3)), ("drop", Some(3))]
    );
    assert_eq!(Arc::strong_count(&value), 2, "the scope keeps its value");
}

#[test]
fn drops_a_pending_future_with_the_value_set_and_then_the_value() {
    let seen = Seen::default();
    let value = Arc::new(5);
    {
        let mut scoped = std::pin::pin!(scope(&VALUE, value.clone(), YieldOnce::new(&seen)));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(scoped.as_mut().poll(&mut cx).is_pending());
    }
    assert_eq!(
        *seen.lock().unwrap(),
        [("poll", Some(5)), ("drop", Some(5))]
    );
    assert_eq!(Arc::strong_count(&value), 1);
}

#[test]
fn drops_an_unpolled_future_with_the_value_set() {
    let seen = Seen::default();
    drop(scope(&VALUE, Arc::new(9), YieldOnce::new(&seen)));
    assert_eq!(*seen.lock().unwrap(), [("drop", Some(9))]);
}

#[test]
fn scopes_nest_and_restore_the_outer_value() {
    let seen = Seen::default();
    let inner_seen = seen.clone();
    let mut scoped = pin!(scope(&VALUE, Arc::new(1), async move {
        record(&inner_seen, "outer");
        let inner = scope(&VALUE, Arc::new(2), async {
            record(&inner_seen, "inner");
        });
        inner.await;
        record(&inner_seen, "outer again");
    }));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(scoped.as_mut().poll(&mut cx).is_ready());
    assert_eq!(
        *seen.lock().unwrap(),
        [
            ("outer", Some(1)),
            ("inner", Some(2)),
            ("outer again", Some(1))
        ]
    );
}

#[test]
fn releases_the_value_with_the_completed_future() {
    let seen = Seen::default();
    let value = Arc::new(6);
    let mut scoped = Box::pin(scope(&VALUE, value.clone(), YieldOnce::new(&seen)));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(scoped.as_mut().poll(&mut cx).is_pending());
    assert_eq!(scoped.as_mut().poll(&mut cx), Poll::Ready(7));
    drop(scoped);
    assert_eq!(Arc::strong_count(&value), 1);
}

/// Polls `scoped` once, which leaves it pending, then drops it while `VALUE` is borrowed in a
/// scope of `outer`, so that the drop cannot set the scope's own value, and returns what the
/// stored future saw.
fn drop_while_borrowed<F: Future>(
    scoped: F,
    seen: &Seen,
    outer: u32,
) -> Vec<(&'static str, Option<u32>)> {
    let mut scoped = Box::pin(scoped);
    let mut cx = Context::from_waker(Waker::noop());
    assert!(scoped.as_mut().poll(&mut cx).is_pending());
    VALUE.sync_scope(Arc::new(outer), || VALUE.with(|_| drop(scoped)));
    seen.lock().unwrap().clone()
}

#[test]
fn drops_a_pending_future_without_its_value_where_the_value_cannot_be_set_as_tokio_does() {
    let seen = Seen::default();
    let value = Arc::new(4);
    let ours = drop_while_borrowed(
        scope(&VALUE, value.clone(), YieldOnce::new(&seen)),
        &seen,
        8,
    );
    assert_eq!(ours, [("poll", Some(4)), ("drop", Some(8))]);
    assert_eq!(Arc::strong_count(&value), 1);

    let tokio_seen = Seen::default();
    let tokio = drop_while_borrowed(
        VALUE.scope(Arc::new(4), YieldOnce::new(&tokio_seen)),
        &tokio_seen,
        8,
    );
    assert_eq!(ours, tokio);
}
