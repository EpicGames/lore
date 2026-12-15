// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use futures::StreamExt;
use lore_base::error::SlowDown;
use lore_storage::Hash;
use lore_storage::KeyValueStream;
use lore_storage::StoreError;

/// A pair no other pair of a test equals.
fn pair(byte: u8) -> (Hash, Hash) {
    (
        Hash::from([byte; 32]),
        Hash::from([byte.wrapping_add(1); 32]),
    )
}

/// A producer that gives up after sending pairs ends the stream with its error, after those pairs.
#[tokio::test]
async fn a_producer_that_gives_up_ends_the_stream_with_its_error() {
    let mut stream = KeyValueStream::spawn(|sender| async move {
        for byte in [1, 3] {
            let _ = sender.send(pair(byte));
        }
        Err(StoreError::from(SlowDown))
    });

    assert_eq!(stream.next().await.map(Result::ok), Some(Some(pair(1))));
    assert_eq!(stream.next().await.map(Result::ok), Some(Some(pair(3))));
    let ended = stream.next().await;
    assert!(
        ended
            .as_ref()
            .is_some_and(|ended| ended.as_ref().is_err_and(StoreError::is_slow_down)),
        "{ended:?}"
    );
    assert!(stream.next().await.is_none());
}

/// Dropping the stream aborts its producer's task, which here would otherwise wait for good.
#[tokio::test]
async fn dropping_the_stream_aborts_its_producer() {
    let (held, released) = tokio::sync::oneshot::channel::<()>();
    let stream = KeyValueStream::spawn(|_sender| async move {
        let _held = held;
        std::future::pending().await
    });

    drop(stream);

    let ended = tokio::time::timeout(std::time::Duration::from_secs(5), released).await;
    assert!(
        ended.as_ref().is_ok_and(|received| received.is_err()),
        "{ended:?}"
    );
}
