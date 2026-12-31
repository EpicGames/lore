// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A notification sender that holds up the announcement of locks, for the tests of both lock
//! services.

use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use lore_base::types::Address;
use lore_base::types::Hash;
use lore_base::types::LockResource;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::notification::NotificationError;
use lore_revision::notification::NotificationSender;
use tokio_util::sync::CancellationToken;

/// A notification sender whose lock and unlock announcements wait until `release` is cancelled, and
/// which is asked for no other.
#[derive(Default)]
pub(crate) struct StalledNotification {
    pub(crate) release: CancellationToken,
    /// How many lock announcements have begun.
    pub(crate) locks: AtomicUsize,
}

#[async_trait]
impl NotificationSender for StalledNotification {
    async fn branch_created(&self, _: RepositoryId, _: BranchId) {
        unreachable!("only locks and unlocks are announced")
    }

    async fn branch_pushed(&self, _: RepositoryId, _: BranchId, _: &str, _: Hash, _: u64) {
        unreachable!("only locks and unlocks are announced")
    }

    async fn branch_deleted(&self, _: RepositoryId, _: BranchId) {
        unreachable!("only locks and unlocks are announced")
    }

    async fn resource_locked(&self, _: RepositoryId, _: BranchId, _: &str, _: &[LockResource]) {
        self.locks.fetch_add(1, Ordering::Relaxed);
        self.release.cancelled().await;
    }

    async fn resource_unlocked(&self, _: RepositoryId, _: BranchId, _: &str, _: &[LockResource]) {
        self.release.cancelled().await;
    }

    async fn obliterate(&self, _: RepositoryId, _: Address) -> Result<(), NotificationError> {
        unreachable!("only locks and unlocks are announced")
    }

    async fn compliance_check(
        &self,
        _: &str,
        _: RepositoryId,
        _: BranchId,
        _: &str,
        _: Hash,
        _: u64,
        _: Option<String>,
    ) {
        unreachable!("only locks and unlocks are announced")
    }
}
