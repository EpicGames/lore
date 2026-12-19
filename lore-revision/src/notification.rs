// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::sync::OnceLock;

use async_trait::async_trait;
use dashmap::DashMap;
use lore_base::error::NotAuthenticated;
use lore_base::error::NotAuthorized;
use lore_base::types::Context;
use lore_base::types::LockResource;
use lore_base::types::ScopeId;
use lore_error_set::prelude::*;
use lore_transport::Connection;
use serde::Serialize;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::errors::is_refusal;
use crate::interface::LoreArray;
use crate::interface::LoreString;
use crate::lore::Address;
use crate::lore::BranchId;
use crate::lore::Hash;
use crate::lore::RepositoryId;
use crate::lore_debug;
use crate::repository::RepositoryContext;
use crate::runtime::Cancellation;
use crate::scope::ScopeVerb;

#[error_set]
pub enum NotificationError {
    NotAuthenticated,
    NotAuthorized,
}

/// Data for a notification that a branch received a new revision.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreNotificationBranchPushedEventData {
    /// Hash of the pushed revision.
    pub revision: Hash,
    /// Sequence number of the pushed revision.
    pub revision_number: u64,
    /// Identifier of the branch that received the revision.
    pub branch: BranchId,
    /// Identifier of the user that pushed the revision.
    pub user_id: LoreString,
}

/// Data for a notification that a branch was created.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreNotificationBranchCreatedEventData {
    /// Identifier of the created branch.
    pub branch: BranchId,
}

/// Data for a notification that a branch was deleted.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreNotificationBranchDeletedEventData {
    /// Identifier of the deleted branch.
    pub branch: BranchId,
}

/// Data for a notification that a repository was renamed.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreNotificationRepositoryRenamedEventData {
    /// Name of the repository after the rename.
    pub name: LoreString,
    /// Name of the repository before the rename. Empty when the rename found the new name
    /// already in place.
    pub previous_name: LoreString,
    /// Identifier of the user that renamed the repository.
    pub user_id: LoreString,
}

/// Data for a notification that resources were locked.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreNotificationResourceLockedEventData {
    /// Identifier of the user that locked the resources.
    pub user_id: LoreString,
    /// Identifier of the branch the resources belong to.
    pub branch: BranchId,
    /// Paths of the locked resources.
    pub paths: LoreArray<LoreString>,
}

/// Data for a notification that resources were unlocked.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreNotificationResourceUnlockedEventData {
    /// Identifier of the user that unlocked the resources.
    pub user_id: LoreString,
    /// Identifier of the branch the resources belong to.
    pub branch: BranchId,
    /// Paths of the unlocked resources.
    pub paths: LoreArray<LoreString>,
}

/// Data for a notification carrying a text message.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoreNotificationTextEventData {
    /// Text content of the notification.
    pub text: LoreString,
}

/// Data for a notification carrying binary content.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoreNotificationBinaryDataEventData {
    /// Binary content of the notification.
    pub data: LoreArray<u8>,
}

/// Data for a notification that a subscription to a repository was established.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreNotificationSubscribedEventData {
    /// Identifier of the subscribed repository.
    pub repository: RepositoryId,
}

/// Data for a notification that a subscription to a repository was removed.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreNotificationUnsubscribedEventData {
    /// Identifier of the unsubscribed repository.
    pub repository: RepositoryId,
}

#[async_trait]
pub trait NotificationService: Send + Sync {
    async fn create_client(
        &self,
        remote: Arc<Connection>,
        endpoint: &str,
    ) -> Result<Arc<dyn NotificationClient>, NotificationError>;
}

#[async_trait]
pub trait NotificationClient {
    /// Subscribes to `repository`, delivering its notifications to the current call's callback
    /// until `stop` is cancelled or the stream ends.
    async fn subscribe_repository(
        self: Arc<Self>,
        repository: RepositoryId,
        stop: CancellationToken,
    ) -> Result<NotificationSubscription, NotificationError>;
}

pub struct NotificationSubscription {
    task: JoinHandle<()>,
    cancellation_token: CancellationToken,
}

impl NotificationSubscription {
    pub fn new(task: JoinHandle<()>, cancellation_token: CancellationToken) -> Self {
        NotificationSubscription {
            task,
            cancellation_token,
        }
    }

    /// Whether the subscription is still listening for notifications.
    ///
    /// A subscription goes inactive when its client gives up on its own, for
    /// example when the network drops and reconnecting keeps failing.
    pub fn is_active(&self) -> bool {
        !self.cancellation_token.is_cancelled() && !self.task.is_finished()
    }

    /// Cancel the subscription and wait for its task to finish.
    async fn shutdown(self) {
        self.cancellation_token.cancel();
        let _ = self.task.await;
    }
}

static NOTIFICATION_SUBSCRIBERS: OnceLock<DashMap<RepositoryId, NotificationSubscription>> =
    OnceLock::new();

fn notification_subscribers() -> &'static DashMap<RepositoryId, NotificationSubscription> {
    NOTIFICATION_SUBSCRIBERS.get_or_init(DashMap::new)
}

/// Subscribe to notifications for the given repository, until an unsubscribe or until `ended` is
/// cancelled. Does nothing where a subscription to the repository is in place, which `ended`
/// then does not end.
pub async fn subscribe(
    repository: Arc<RepositoryContext>,
    ended: Cancellation,
) -> Result<(), NotificationError> {
    if let Some(subscriber) = notification_subscribers().get(&repository.id)
        && subscriber.is_active()
    {
        return Ok(());
    }

    // A client that bailed out leaves its entry behind. Drop it so the caller
    // can resubscribe without having to unsubscribe first.
    if let Some((_, stale)) = notification_subscribers().remove(&repository.id) {
        lore_debug!(
            "Discarding inactive notification subscription for {}",
            repository.id
        );
        stale.shutdown().await;
    }

    let remote = match repository.remote().await {
        Ok(remote) => remote,
        Err(err) if is_refusal(&err) => {
            return Err(err).forward_any("connecting to remote for notifications");
        }
        Err(_) => {
            return Err(NotificationError::internal(
                "notifications not available when offline",
            ));
        }
    };

    let remote_url = remote.remote_url.to_string();
    let endpoint = remote.environment.notification_url(&remote_url).to_string();

    lore_debug!("Creating notification client");
    let client = create_client(remote, &endpoint).await?;

    lore_debug!(
        "Subscribe to repository notifications for {}",
        repository.id
    );
    let subscriber = client
        .subscribe_repository(repository.id, ended.child_token())
        .await?;
    // A concurrent subscribe may have won the race; stop its task rather than
    // detaching it by dropping the join handle.
    if let Some(previous) = notification_subscribers().insert(repository.id, subscriber) {
        previous.shutdown().await;
    }
    lore_debug!(
        "Subscribed to repository notifications for {}",
        repository.id
    );

    Ok(())
}

/// Unsubscribe from notifications for the given repository
pub async fn unsubscribe(repository: Arc<RepositoryContext>) -> Result<(), NotificationError> {
    let Some((_, subscriber)) = notification_subscribers().remove(&repository.id) else {
        return Err(NotificationError::internal(
            "notifications not available when offline",
        ));
    };

    lore_debug!("Unsubscribing notification client from {}", repository.id);

    subscriber.shutdown().await;

    lore_debug!("Unsubscribed notification client from {}", repository.id);

    Ok(())
}

async fn create_client(
    remote: Arc<Connection>,
    endpoint: &str,
) -> Result<Arc<dyn NotificationClient>, NotificationError> {
    lore_debug!("Creating notification client for endpoint: {}", endpoint);
    let service_name = endpoint.split("://").next().unwrap_or("lores");
    let Some(service) = notification_service_registry().get(service_name) else {
        return Err(NotificationError::internal(
            "notification service type not supported",
        ));
    };

    service.value().create_client(remote, endpoint).await
}

static NOTIFICATION_SERVICE: OnceLock<DashMap<String, Arc<dyn NotificationService>>> =
    OnceLock::new();

fn notification_service_registry() -> &'static DashMap<String, Arc<dyn NotificationService>> {
    NOTIFICATION_SERVICE.get_or_init(DashMap::new)
}

pub fn register_notification_service(id: &str, service: Arc<dyn NotificationService>) {
    notification_service_registry().insert(id.to_string(), service);
}

/// A file whose chain latest advanced, which [`NotificationSender::latest_advanced`] publishes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LatestAdvancedFile {
    /// The file's id.
    pub file_id: Context,
    /// The revision of the file's chain latest after it advanced.
    pub revision: Hash,
}

/// Sends a repository's notifications to their subscribers. A caller can await a call where no
/// deadline stops it, so each call must return promptly.
#[async_trait]
pub trait NotificationSender
where
    Self: Send + Sync,
{
    async fn branch_created(&self, repository: RepositoryId, branch: BranchId);

    async fn branch_pushed(
        &self,
        repository: RepositoryId,
        branch: BranchId,
        user_id: &str,
        revision: Hash,
        revision_number: u64,
    );

    async fn branch_deleted(&self, repository: RepositoryId, branch: BranchId);

    async fn resource_locked(
        &self,
        repository: RepositoryId,
        branch: BranchId,
        user_id: &str,
        resources: &[LockResource],
    );

    async fn resource_unlocked(
        &self,
        repository: RepositoryId,
        branch: BranchId,
        user_id: &str,
        resources: &[LockResource],
    );

    async fn obliterate(
        &self,
        repository: RepositoryId,
        address: Address,
    ) -> Result<(), NotificationError>;

    #[allow(clippy::too_many_arguments)]
    async fn compliance_check(
        &self,
        stream_name: &str,
        repository: RepositoryId,
        branch: BranchId,
        user_id: &str,
        revision: Hash,
        revision_number: u64,
        ip_addr: Option<String>,
    );

    /// Publishes a `RepositoryRenamed` event for `repository`.
    ///
    /// `previous_name` is empty when the rename found `name` already in place on the repository.
    /// Subscribers may receive the same rename more than once when a caller repeats an interrupted
    /// rename.
    async fn repository_renamed(
        &self,
        _repository: RepositoryId,
        _name: &str,
        _previous_name: &str,
        _user_id: &str,
    ) {
        // Default no-op keeps out-of-tree notification plugins building until they adopt it.
    }

    /// Publishes `LatestAdvanced` events for `repository`: the chain latest of each file in
    /// `files`, in the scope `scope_id`, advanced to the file's revision. A sender may split
    /// `files` over several events.
    ///
    /// The default publishes nothing.
    async fn latest_advanced(
        &self,
        _repository: RepositoryId,
        _scope_id: ScopeId,
        _files: &[LatestAdvancedFile],
    ) {
    }

    /// Publishes a `ScopeChanged` event for `repository`: the lifecycle write `verb` changed the
    /// scope `scope_id`.
    ///
    /// The default publishes nothing.
    async fn scope_changed(&self, _repository: RepositoryId, _scope_id: ScopeId, _verb: ScopeVerb) {
    }
}
