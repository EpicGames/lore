// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore_base::cancellation::Cancellation;

mod child {
    use super::*;

    #[test]
    fn a_child_is_cancelled_with_its_parent_and_not_the_other_way() {
        let parent = Cancellation::new();
        let child = parent.child();
        child.cancel();
        assert!(child.is_cancelled());
        assert!(!parent.is_cancelled());

        let other = parent.child();
        parent.cancel();
        assert!(other.is_cancelled());
    }

    #[test]
    fn a_child_is_cancelled_itself_only_by_its_own_cancel() {
        let parent = Cancellation::new();
        let child = parent.child();
        parent.cancel();
        assert!(!child.is_cancelled_itself());
        child.cancel();
        assert!(child.is_cancelled_itself());
    }
}

mod cancel_on_drop {
    use super::*;

    #[test]
    fn dropping_the_guard_cancels() {
        let cancellation = Cancellation::new();
        drop(cancellation.clone().cancel_on_drop());
        assert!(cancellation.is_cancelled());
    }
}

mod cancelled {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn waiting_on_a_child_ends_when_its_parent_is_cancelled() {
        let parent = Cancellation::new();
        let waiting = parent.child().cancelled();
        parent.cancel();
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("the wait ends once the parent is cancelled");
    }

    #[tokio::test]
    async fn waiting_after_a_cancel_ends_at_once() {
        let cancellation = Cancellation::new();
        cancellation.cancel();
        tokio::time::timeout(Duration::from_secs(5), cancellation.cancelled())
            .await
            .expect("the wait ends at once");
    }

    #[tokio::test]
    async fn waiting_on_a_child_after_its_parent_is_cancelled_ends_at_once() {
        let parent = Cancellation::new();
        let child = parent.child();
        parent.cancel();
        tokio::time::timeout(Duration::from_secs(5), child.cancelled())
            .await
            .expect("the wait ends at once");
    }
}

mod unless_cancelled {
    use std::pin::pin;
    use std::task::Poll;
    use std::time::Duration;

    use lore_base::cancellation::no_cancel;
    use lore_base::cancellation::test_util::on_call;
    use lore_base::cancellation::unless_cancelled;
    use lore_base::error::Cancelled;

    use super::*;

    /// Whether `future` is still pending after one poll.
    async fn is_pending<F: Future>(mut future: std::pin::Pin<&mut F>) -> bool {
        std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx).is_pending())).await
    }

    #[tokio::test]
    async fn a_ready_wait_ends_with_its_output_on_a_cancelled_call() {
        let cancellation = Cancellation::new();
        cancellation.cancel();
        let output = on_call(&cancellation, unless_cancelled(std::future::ready(7))).await;
        assert!(matches!(output, Ok(7)));
    }

    #[tokio::test]
    async fn a_wait_pending_only_for_the_tasks_budget_ends_with_its_output_on_a_cancelled_call() {
        let cancellation = Cancellation::new();
        cancellation.cancel();
        let mutex = tokio::sync::Mutex::new(());
        let acquired = on_call(&cancellation, async {
            let mut waiting = pin!(unless_cancelled(mutex.lock()));
            let pending = std::future::poll_fn(|cx| {
                while pin!(tokio::task::coop::consume_budget())
                    .poll(cx)
                    .is_ready()
                {}
                Poll::Ready(waiting.as_mut().poll(cx).is_pending())
            })
            .await;
            (pending, waiting.await.is_ok())
        })
        .await;
        assert_eq!(acquired, (true, true));
    }

    #[tokio::test]
    async fn a_cancel_ends_a_wait_first_pending_while_the_tasks_budget_was_spent() {
        let cancellation = Cancellation::new();
        cancellation.cancel();
        let call = cancellation.clone();
        let waiting = lore_base::lore_spawn!(async move {
            on_call(&call, async {
                std::future::poll_fn(|cx| {
                    while tokio::task::coop::has_budget_remaining() {
                        let _ = pin!(tokio::task::coop::consume_budget()).poll(cx);
                    }
                    Poll::Ready(())
                })
                .await;
                unless_cancelled(std::future::pending::<()>()).await
            })
            .await
        });
        let ended = tokio::time::timeout(Duration::from_secs(5), waiting).await;
        assert!(matches!(ended, Ok(Ok(Err(Cancelled)))));
    }

    #[tokio::test]
    async fn outside_a_call_that_can_be_cancelled_it_waits_for_its_wait() {
        let (send, receive) = tokio::sync::oneshot::channel();
        let mut waiting = pin!(unless_cancelled(receive));
        assert!(is_pending(waiting.as_mut()).await);
        send.send(3).expect("the wait receives");
        assert!(matches!(waiting.await, Ok(Ok(3))));
    }

    #[tokio::test]
    async fn a_cancel_ends_a_pending_wait() {
        let cancellation = Cancellation::new();
        let ended = on_call(&cancellation, async {
            let mut waiting = pin!(unless_cancelled(std::future::pending::<()>()));
            assert!(is_pending(waiting.as_mut()).await);
            cancellation.cancel();
            tokio::time::timeout(Duration::from_secs(5), waiting).await
        })
        .await;
        assert!(matches!(ended, Ok(Err(Cancelled))));
    }

    #[tokio::test]
    async fn a_no_cancel_guard_holds_the_cancel_back_until_it_is_dropped() {
        let cancellation = Cancellation::new();
        let ended = on_call(&cancellation, async {
            let guard = no_cancel();
            let mut waiting = pin!(unless_cancelled(std::future::pending::<()>()));
            assert!(is_pending(waiting.as_mut()).await);
            cancellation.cancel();
            assert!(is_pending(waiting.as_mut()).await);
            drop(guard);
            tokio::time::timeout(Duration::from_secs(5), waiting).await
        })
        .await;
        assert!(matches!(ended, Ok(Err(Cancelled))));
    }
}

mod sweep {
    use lore_base::cancellation::test_util::end_sweep;
    use lore_base::cancellation::test_util::start_sweep;
    use lore_base::cancellation::test_util::start_sweep_at;

    use super::*;

    /// Checks `call` at two sites, answering whether it is cancelled after each.
    fn check_twice(call: &Cancellation) -> [bool; 2] {
        drop(call.cancelled());
        let first = call.is_cancelled();
        drop(call.cancelled());
        [first, call.is_cancelled()]
    }

    #[test]
    fn a_sweep_at_a_site_cancels_at_its_first_hit_alone() {
        let call = Cancellation::new();
        let counting = start_sweep(&call, 0);
        check_twice(&call);
        end_sweep(&counting);
        let sites = counting.sites();
        assert_eq!(sites.len(), 2);

        let aimed = start_sweep_at(&call, sites[1]);
        let cancelled = check_twice(&call.child());
        let after = check_twice(&call.child());
        end_sweep(&aimed);
        assert_eq!(cancelled, [false, true]);
        assert_eq!(after, [false, false], "the sweep stops once");
        assert_eq!(aimed.stopped_at(), Some(sites[1]));
        assert!(
            !call.is_cancelled(),
            "the sweep cancels the call it stops alone"
        );
    }
}
