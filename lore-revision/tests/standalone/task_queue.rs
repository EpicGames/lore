// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The rate limit of a [`TaskQueue`]. A process of its own, as the test holds two tasks to finishing
//! within a second of wall-clock time, which the load of other tests in the process would stretch.
//! Other test processes still share the machine, so each task sleeps for half the bound: the
//! shortest sleep with which two tasks run one after the other still miss it.
#[cfg(test)]
mod test {
    use std::time::Duration;
    use std::time::Instant;

    use lore_base::runtime::LORE_CONTEXT;
    use lore_revision::util::task_queue::TaskQueue;
    use tokio::sync::Semaphore;

    use crate::helper::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[tokio::test]
    async fn test_throughput_limit() -> TestResult {
        lore_base::own_process!(Ok(()));
        let execution = setup_test_execution();
        LORE_CONTEXT
            .scope(execution, async move {
                let queue =
                    TaskQueue::new(1, Semaphore::MAX_PERMITS, Semaphore::MAX_PERMITS, vec![]);

                let now = Instant::now();

                let rx1 = queue.submit(Box::pin(async { 0 })).await?;
                let rx2 = queue.submit(Box::pin(async { 1 })).await?;

                assert_eq!(0, rx1.await.unwrap());
                assert_eq!(1, rx2.await.unwrap());

                // This is a super-janky way to test this, but unfortunately there doesn't seem to be
                // any way to use governor's built in `FakeRelativeClock` when we're converting a stream to
                // a rate-limited stream (`StreamRateLimitExt` requires the clock impl to be
                // `ReasonablyRealTime` which `FakeRelativeClock` is not). So... we resort to the fact that
                // we're only allowed to process 1 task per second, so it should have taken more than 1
                // second to process the two tasks we submitted.
                assert!(now.elapsed().as_millis() >= 1000);

                let queue =
                    TaskQueue::new(2, Semaphore::MAX_PERMITS, Semaphore::MAX_PERMITS, vec![]);

                let now = Instant::now();

                // Add a delay to the task execution such that if the tasks were run serially they would
                // exceed the deadline.
                let rx3 = queue
                    .submit(Box::pin(async {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        2
                    }))
                    .await?;
                let rx4 = queue
                    .submit(Box::pin(async {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        3
                    }))
                    .await?;

                assert_eq!(2, rx3.await.unwrap());
                assert_eq!(3, rx4.await.unwrap());

                // With a quota of 2 per second, we should now have processed the tasks in less than a
                // second.
                assert!(now.elapsed().as_millis() < 1000);

                Ok(())
            })
            .await
    }
}
