// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::time::Duration;
use std::time::SystemTime;

use lore_base::runtime::LORE_CONTEXT;
use lore_revision::util::task_queue::TaskQueue;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::helper::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test]
async fn test_concurrency_limit() -> TestResult {
    let execution = setup_test_execution();
    LORE_CONTEXT
        .scope(execution, async move {
            let queue = TaskQueue::new(u32::MAX, 1, Semaphore::MAX_PERMITS, vec![]);

            let start = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)?
                .as_millis();

            let rx1 = queue
                .submit(Box::pin(async move {
                    // We need to introduce some delay to ensure the task doesn't complete before the
                    // next one is submitted.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    SystemTime::now()
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .unwrap()
                        .as_millis()
                        - start
                }))
                .await?;
            let rx2 = queue
                .submit(Box::pin(async move {
                    SystemTime::now()
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .unwrap()
                        .as_millis()
                        - start
                }))
                .await?;

            let elapsed = rx1.await.unwrap();
            let elapsed2 = rx2.await.unwrap();

            assert!(elapsed >= 100);
            assert!(elapsed2 >= elapsed);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn test_concurrency_limit_not_exceeded() -> TestResult {
    let execution = setup_test_execution();
    LORE_CONTEXT
        .scope(execution, async move {
            let limit = 10;
            let queue = TaskQueue::new(u32::MAX, limit, Semaphore::MAX_PERMITS, vec![]);

            let mut tasks = JoinSet::new();
            for i in 0..limit {
                #[allow(clippy::disallowed_methods)]
                tasks.spawn(
                    queue
                        .submit(Box::pin(async move {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            i
                        }))
                        .await
                        .unwrap(),
                );
            }

            while tasks.join_next().await.is_some() {}

            assert_eq!(0, queue.rate_limited_count().await);

            Ok(())
        })
        .await
}
