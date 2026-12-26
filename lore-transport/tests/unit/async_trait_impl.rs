// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_macro::async_trait_impl` implementing a trait declared with `#[async_trait]`.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;

/// Counts its drops in the counter it holds.
struct Guard(Arc<AtomicUsize>);

impl Drop for Guard {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[async_trait]
trait Tally: Send + Sync {
    type Error;

    async fn add(&self, by: usize, guard: Guard) -> Result<usize, Self::Error>;

    async fn record(&self, into: &mut Vec<usize>, _: Guard);

    async fn total(self: Arc<Self>) -> usize;

    async fn pause(self: Arc<Self>);

    async fn bump(self: Box<Self>) -> usize;
}

struct Counter(AtomicUsize);

#[lore_macro::async_trait_impl]
impl Tally for Counter {
    type Error = ();

    async fn add(&self, by: usize, guard: Guard) -> Result<usize, Self::Error> {
        assert_eq!(std::mem::size_of::<<Self as Tally>::Error>(), 0);
        tokio::task::yield_now().await;
        let total = self.0.fetch_add(by, Ordering::SeqCst) + by;
        drop(guard);
        Ok(total)
    }

    async fn record(&self, into: &mut Vec<usize>, _: Guard) {
        tokio::task::yield_now().await;
        into.push(self.0.load(Ordering::SeqCst));
    }

    async fn total(self: Arc<Self>) -> usize {
        self.0.load(Ordering::SeqCst)
    }

    async fn pause(self: Arc<Self>) {
        tokio::task::yield_now().await;
    }

    async fn bump(mut self: Box<Self>) -> usize {
        tokio::task::yield_now().await;
        *self.0.get_mut() += 1;
        *self.0.get_mut()
    }
}

trait Labelled {
    type Label;
}

#[async_trait]
trait Named: Labelled + Send + Sync {
    async fn label(&self) -> <Self as Labelled>::Label;
}

struct Tag(&'static str);

impl Labelled for Tag {
    type Label = &'static str;
}

#[lore_macro::async_trait_impl]
impl Named for Tag {
    async fn label(&self) -> <Self as Labelled>::Label {
        tokio::task::yield_now().await;
        self.0
    }
}

fn counter() -> Arc<dyn Tally<Error = ()>> {
    Arc::new(Counter(AtomicUsize::new(0)))
}

#[tokio::test]
async fn methods_answer_through_the_trait_object() {
    let tally = counter();
    let drops = Arc::new(AtomicUsize::new(0));
    assert_eq!(tally.add(2, Guard(drops.clone())).await, Ok(2));
    assert_eq!(tally.add(3, Guard(drops.clone())).await, Ok(5));
    let mut recorded = Vec::new();
    tally.record(&mut recorded, Guard(drops.clone())).await;
    assert_eq!(recorded, [5]);
    assert_eq!(tally.clone().total().await, 5);
    assert_eq!(drops.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn an_argument_lives_as_long_as_the_future() {
    let tally = counter();
    let drops = Arc::new(AtomicUsize::new(0));
    let mut recorded = Vec::new();
    let mut pending = tally.record(&mut recorded, Guard(drops.clone()));
    assert!(futures::poll!(&mut pending).is_pending());
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    pending.await;
    assert_eq!(drops.load(Ordering::SeqCst), 1);

    let mut pending = tally.add(1, Guard(drops.clone()));
    assert!(futures::poll!(&mut pending).is_pending());
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    drop(pending);
    assert_eq!(drops.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_receiver_the_body_ignores_lives_as_long_as_the_future() {
    let tally = counter();
    let mut pending = tally.clone().pause();
    assert!(futures::poll!(&mut pending).is_pending());
    assert_eq!(Arc::strong_count(&tally), 2);
    pending.await;
    assert_eq!(Arc::strong_count(&tally), 1);
}

#[tokio::test]
async fn a_method_names_an_associated_type_of_a_supertrait_through_it() {
    assert_eq!(Named::label(&Tag("tag")).await, "tag");
}

#[tokio::test]
async fn a_receiver_taken_by_value_keeps_its_mut() {
    let tally: Box<dyn Tally<Error = ()>> = Box::new(Counter(AtomicUsize::new(4)));
    assert_eq!(tally.bump().await, 5);
}
