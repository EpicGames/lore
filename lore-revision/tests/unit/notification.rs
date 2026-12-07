// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Subscribing to a repository's notifications.

use lore_base::error::Disconnected;
use lore_base::error::NotAuthorized;
use lore_revision::notification::NotificationError;
use lore_revision::notification::subscribe;
use lore_revision::repository::RemoteState;
use lore_revision::runtime::Cancellation;
use lore_revision::test_util::context_with_state;
use lore_transport::ProtocolError;

use crate::immutable::session_tests::under_execution_context;

/// A subscription whose connect the remote refuses fails with the refusal, and one whose connect
/// fails for any other reason fails as an internal error.
#[tokio::test]
async fn a_subscription_whose_connect_is_refused_fails_with_the_refusal() {
    type Failed = fn(&NotificationError) -> bool;
    let cases: [(ProtocolError, Failed); 2] = [
        (
            ProtocolError::from(NotAuthorized),
            NotificationError::is_not_authorized,
        ),
        (
            ProtocolError::from(Disconnected),
            NotificationError::is_internal,
        ),
    ];
    for (connect, failed) in cases {
        let repository = context_with_state(RemoteState::Failed(connect.clone())).await;

        let subscribed =
            under_execution_context(|| subscribe(repository, Cancellation::new())).await;

        assert!(
            subscribed.as_ref().is_err_and(failed),
            "a connect failing with {connect:?}: got {subscribed:?}"
        );
    }
}

mod ended {
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::time::Duration;

    use async_trait::async_trait;
    use lore_revision::lore::RepositoryId;
    use lore_revision::notification::NotificationClient;
    use lore_revision::notification::NotificationError;
    use lore_revision::notification::NotificationService;
    use lore_revision::notification::NotificationSubscription;
    use lore_revision::notification::register_notification_service;
    use lore_revision::notification::subscribe;
    use lore_revision::repository::RemoteState;
    use lore_revision::runtime::Cancellation;
    use lore_revision::test_util::context_built;
    use lore_transport::Connection;
    use tokio_util::sync::CancellationToken;

    use crate::immutable::session_tests::under_execution_context;

    /// A notification service whose subscriptions hand their stop token to the test.
    struct StopHandingService(Arc<Mutex<Option<CancellationToken>>>);

    struct StopHandingClient(Arc<Mutex<Option<CancellationToken>>>);

    #[async_trait]
    impl NotificationService for StopHandingService {
        async fn create_client(
            &self,
            _remote: Arc<Connection>,
            _endpoint: &str,
        ) -> Result<Arc<dyn NotificationClient>, NotificationError> {
            Ok(Arc::new(StopHandingClient(self.0.clone())))
        }
    }

    #[async_trait]
    impl NotificationClient for StopHandingClient {
        async fn subscribe_repository(
            self: Arc<Self>,
            _repository: RepositoryId,
            stop: CancellationToken,
        ) -> Result<NotificationSubscription, NotificationError> {
            *self.0.lock().unwrap() = Some(stop.clone());
            let delivery = lore_base::lore_spawn!(async move { stop.cancelled().await });
            Ok(NotificationSubscription::new(
                delivery,
                CancellationToken::new(),
            ))
        }
    }

    /// A subscription stops once the cancellation that ends it is cancelled, as a cancel of the
    /// subscribing call's token, or shutdown, cancels it.
    #[tokio::test]
    async fn a_subscription_stops_once_it_is_ended() {
        let handed: Arc<Mutex<Option<CancellationToken>>> = Arc::default();
        register_notification_service("lore", Arc::new(StopHandingService(handed.clone())));
        let repository = context_built(
            RemoteState::Connected(Connection::detached(Vec::new())),
            |mut context| {
                context.id = RepositoryId::from(uuid::Uuid::now_v7());
                context
            },
        )
        .await;
        let ended = Cancellation::new();

        under_execution_context(|| subscribe(repository, ended.clone()))
            .await
            .expect("the subscription is in place");
        let stop = handed
            .lock()
            .unwrap()
            .clone()
            .expect("the client got a stop");
        assert!(!stop.is_cancelled());

        ended.cancel();
        tokio::time::timeout(Duration::from_secs(5), stop.cancelled())
            .await
            .expect("the subscription stops once it is ended");
    }
}
