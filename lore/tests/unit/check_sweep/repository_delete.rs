// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The sweep of the delete of a remote repository, over a remote that serves a repository service
//! of the test's own.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use lore::repository::LoreRepositoryDeleteArgs;
use lore_base::cancellation::test_util::end_sweep;
use lore_base::cancellation::test_util::start_sweep;
use lore_base::cancellation::test_util::start_sweep_at;
use lore_base::error::Cancelled;
use lore_base::test_util::TempDir;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::RepositoryId;
use lore_base::types::Scope;
use lore_base::types::ScopeId;
use lore_error_set::FfiError;
use lore_revision::interface::LoreGlobalArgs;
use lore_transport::MetadataSetResult;
use lore_transport::ProtocolError;
use lore_transport::RepositoryData;
use lore_transport::RepositoryRenameError;
use lore_transport::ScopeLookup;
use lore_transport::ScopeQuery;
use lore_transport::ScopeRequestError;
use lore_transport::test_util::held_protocol::HeldProtocol;
use lore_transport::test_util::held_protocol::register_scheme;
use tokio::sync::Notify;
use tokio::sync::Semaphore;

use super::assert_completed_once;
use super::by_file;
use super::distinct_sites;
use super::storage::Serving;
use super::within_ten_seconds;
use crate::call::test_support::recording_callback;

/// A repository service that answers a query for any name with the repository `id`, and counts
/// each delete, which it holds where `held` is set until the test releases it.
struct Deleting {
    id: RepositoryId,
    deletes: AtomicUsize,
    held: Option<Held>,
}

/// Where a delete waits: `reached` is notified as a delete arrives, which waits for a permit of
/// `release`.
struct Held {
    reached: Notify,
    release: Semaphore,
}

impl Deleting {
    fn new(held: bool) -> Self {
        Self {
            id: RepositoryId::from(uuid::Uuid::now_v7()),
            deletes: AtomicUsize::new(0),
            held: held.then(|| Held {
                reached: Notify::new(),
                release: Semaphore::new(0),
            }),
        }
    }
}

/// The failure of a request the service does not serve.
fn not_served() -> ProtocolError {
    ProtocolError::internal("the test's repository service serves only queries and deletes")
}

/// [`not_served`] for a scope request.
fn scope_not_served() -> ScopeRequestError {
    ScopeRequestError::internal("the test's repository service serves no scope")
}

#[async_trait::async_trait]
impl lore_transport::Repository for Deleting {
    async fn create(
        &self,
        _: RepositoryId,
        _: &str,
        _: &str,
        _: Context,
        _: &str,
        _: &str,
        _: u64,
    ) -> Result<RepositoryData, ProtocolError> {
        Err(not_served())
    }

    async fn delete(&self, id: RepositoryId) -> Result<(), ProtocolError> {
        assert_eq!(id, self.id, "the delete names the queried repository");
        self.deletes.fetch_add(1, Ordering::SeqCst);
        if let Some(held) = &self.held {
            held.reached.notify_one();
            let _released = held
                .release
                .acquire()
                .await
                .expect("the release stays open");
        }
        Ok(())
    }

    async fn rename(&self, _: RepositoryId, _: &str) -> Result<(), RepositoryRenameError> {
        Err(RepositoryRenameError::internal(
            "the test's repository service renames no repository",
        ))
    }

    async fn query(
        &self,
        _: Option<RepositoryId>,
        name: Option<&str>,
    ) -> Result<RepositoryData, ProtocolError> {
        Ok(RepositoryData {
            id: self.id,
            name: name.unwrap_or_default().to_string(),
            metadata: Hash::default(),
        })
    }

    async fn list(&self) -> Result<Vec<RepositoryData>, ProtocolError> {
        Err(not_served())
    }

    async fn metadata_get(&self, _: RepositoryId) -> Result<Hash, ProtocolError> {
        Err(not_served())
    }

    async fn metadata_set(
        &self,
        _: RepositoryId,
        _: Hash,
        _: Hash,
    ) -> Result<MetadataSetResult, ProtocolError> {
        Err(not_served())
    }

    async fn scope_create(
        &self,
        _: RepositoryId,
        _: ScopeId,
        _: &str,
    ) -> Result<Scope, ScopeRequestError> {
        Err(scope_not_served())
    }

    async fn scope_get(
        &self,
        _: RepositoryId,
        _: ScopeQuery<'_>,
    ) -> Result<Scope, ScopeRequestError> {
        Err(scope_not_served())
    }

    async fn scope_get_counted(
        &self,
        _: RepositoryId,
        _: ScopeQuery<'_>,
    ) -> Result<ScopeLookup, ScopeRequestError> {
        Err(scope_not_served())
    }

    async fn scope_rename(
        &self,
        _: RepositoryId,
        _: ScopeId,
        _: &str,
    ) -> Result<Scope, ScopeRequestError> {
        Err(scope_not_served())
    }

    async fn scope_archive(&self, _: RepositoryId, _: ScopeId) -> Result<Scope, ScopeRequestError> {
        Err(scope_not_served())
    }

    async fn scope_purge(&self, _: RepositoryId, _: ScopeId) -> Result<(), ScopeRequestError> {
        Err(scope_not_served())
    }
}

/// The URL of a repository named `name` on a remote that serves `service`.
fn served_url(service: &Arc<Deleting>, name: &str) -> String {
    let scheme = register_scheme(Arc::new(Serving {
        repository: Some(service.clone()),
        ..Serving::default()
    }));
    format!("{scheme}://remote.invalid/{name}")
}

/// The delete of the repository at `url`, made from `directory` with `token`, with its status
/// and events.
async fn delete(directory: &std::path::Path, url: &str, token: u32) -> (i32, super::Recorded) {
    let (events, callback) = recording_callback();
    let status = lore::repository::delete(
        LoreGlobalArgs {
            repository_path: directory.display().to_string().into(),
            cancel_token: token,
            ..LoreGlobalArgs::default()
        },
        LoreRepositoryDeleteArgs {
            repository_url: url.into(),
        },
        callback,
    )
    .await;
    (status, events)
}

/// A delete of a remote repository stops before it connects and before its request, and then
/// sends no request; one run to its end sends one. A delete made again in the same process sends
/// its request.
#[tokio::test(flavor = "multi_thread")]
async fn repository_delete_stops_before_its_request() {
    let directory = TempDir::new("lore-sweep-repository-delete-");
    let service = Arc::new(Deleting::new(false));
    let url = served_url(&service, "doomed");
    let (connected, _) = delete(directory.path(), &url, 0).await;
    assert_eq!(connected, 0, "the delete that connects to the remote");

    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let counting = start_sweep(&within, 0);
    let (status, events) = delete(directory.path(), &url, token).await;
    end_sweep(&counting);
    assert_completed_once(&events, status);
    assert_eq!(status, 0, "the counted delete succeeds");
    let counted = counting.sites();
    assert_eq!(
        by_file(&counted),
        [("lore-revision/src/repository/delete.rs".to_string(), 2)].into(),
        "the delete checks where it is documented to"
    );
    for (site, location) in distinct_sites(&counted) {
        let before = service.deletes.load(Ordering::SeqCst);
        let sweep = start_sweep_at(&within, location);
        let (status, events) = delete(directory.path(), &url, token).await;
        end_sweep(&sweep);
        assert_completed_once(&events, status);
        assert_eq!(sweep.stopped_at(), Some(location), "stopped at {site}");
        assert_eq!(status, Cancelled.ffi_code(), "stopped at {site}");
        assert_eq!(
            service.deletes.load(Ordering::SeqCst),
            before,
            "a stopped delete sends no request"
        );
        let (again, _) = delete(directory.path(), &url, 0).await;
        assert_eq!(again, 0, "the delete made again");
        assert_eq!(service.deletes.load(Ordering::SeqCst), before + 1);
    }
    lore::cancel::destroy(token);
}

/// A cancel while a delete of a remote repository waits for the connect ends the call as cancelled
/// with no request sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_delete_cancelled_while_it_connects_sends_nothing() {
    let directory = TempDir::new("lore-repository-delete-connect-");
    let protocol = Arc::new(HeldProtocol::holding_environment());
    let scheme = register_scheme(protocol.clone());
    let token = lore::cancel::create();
    let url = format!("{scheme}://remote.invalid/doomed");
    let deleting = {
        let directory = directory.path().to_path_buf();
        lore_base::lore_spawn!(async move { delete(&directory, &url, token).await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while protocol.environment_requests() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the delete connects");
    lore::cancel::cancel(token);
    let (status, events) = within_ten_seconds(deleting).await;
    protocol.release();
    lore::cancel::destroy(token);
    assert_completed_once(&events, status);
    assert_eq!(status, Cancelled.ffi_code());
}

/// A cancel that arrives while the request of a delete of a remote repository is in flight ends
/// in success, as the request was sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_while_a_repository_delete_request_is_in_flight_ends_in_success() {
    let directory = TempDir::new("lore-repository-delete-in-flight-");
    let service = Arc::new(Deleting::new(true));
    let url = served_url(&service, "doomed");
    let token = lore::cancel::create();
    let deleting = {
        let directory = directory.path().to_path_buf();
        lore_base::lore_spawn!(async move { delete(&directory, &url, token).await })
    };
    let held = service.held.as_ref().expect("the service holds deletes");
    tokio::time::timeout(std::time::Duration::from_secs(10), held.reached.notified())
        .await
        .expect("the request arrives");
    lore::cancel::cancel(token);
    held.release.add_permits(1);
    let (status, events) = within_ten_seconds(deleting).await;
    lore::cancel::destroy(token);
    assert_completed_once(&events, status);
    assert_eq!(status, 0, "the request sent is reported");
    assert_eq!(service.deletes.load(Ordering::SeqCst), 1);
}
