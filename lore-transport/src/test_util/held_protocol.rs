// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A test protocol that holds one step of a connect until the test releases it, the server
//! environment it answers with, and the registration of a protocol under a scheme of its own.

use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use lore_base::error::Disconnected;
use lore_base::types::Partition;
use lore_base::types::RepositoryId;
use tokio::sync::Semaphore;

use crate::auth::AuthEndpoint;
use crate::connection::Connection;
use crate::connection::SuppliedCredentials;
use crate::error::ProtocolError;
use crate::quic::client::CongestionAlgorithm;
use crate::traits::Admin;
use crate::traits::Environment;
use crate::traits::Lock;
use crate::traits::Protocol;
use crate::traits::Repository;
use crate::traits::Revision;
use crate::traits::Storage;
use crate::types::EnvironmentConfig;

/// A server environment that advertises no authentication and no endpoint of its own.
pub struct Unauthenticated;

/// A server environment that advertises no authentication, and the configuration it holds.
pub struct Advertising(pub EnvironmentConfig);

#[async_trait]
impl Environment for Advertising {
    async fn get(&self) -> Result<EnvironmentConfig, ProtocolError> {
        Ok(self.0.clone())
    }
}

#[async_trait]
impl Environment for Unauthenticated {
    async fn get(&self) -> Result<EnvironmentConfig, ProtocolError> {
        Ok(EnvironmentConfig::default())
    }
}

/// Registers `protocol` under a scheme no other registration in the process takes, and answers
/// the scheme. The scheme stays registered until the process ends: the transport has no way to
/// remove one.
pub fn register_scheme(protocol: Arc<dyn Protocol>) -> String {
    static REGISTERED: AtomicUsize = AtomicUsize::new(0);
    let scheme = format!(
        "test-protocol-{}",
        REGISTERED.fetch_add(1, Ordering::Relaxed)
    );
    crate::connection::add(&scheme, protocol).expect("registering the scheme");
    scheme
}

/// A remote whose server advertises no authentication, and which holds one step of a connect
/// until [`release`](Self::release): the answer to the environment request, which every connect
/// makes first, or the connect of the revision service. It answers each connect of the revision
/// service with a service the function it is given builds for that connect, and fails the connect
/// of every other service, and of the revision service where it is given no function, as
/// disconnected, except the lock service of a repository it is given one for. It answers the
/// environment request with the configuration it is given, none by default. It counts the
/// environment requests it answers or holds.
pub struct HeldProtocol {
    environment_release: Option<Semaphore>,
    revision_release: Option<Semaphore>,
    revision: Option<Box<dyn Fn() -> Arc<dyn Revision> + Send + Sync>>,
    environment: EnvironmentConfig,
    locks: Vec<(RepositoryId, Arc<dyn Lock>)>,
    unnamed_locks: Vec<(RepositoryId, Arc<dyn Lock>)>,
    environments: AtomicUsize,
}

impl HeldProtocol {
    /// A protocol that holds the answer to each environment request, and serves no revision
    /// service.
    pub fn holding_environment() -> Self {
        Self {
            environment_release: Some(Semaphore::new(0)),
            revision_release: None,
            revision: None,
            environment: EnvironmentConfig::default(),
            locks: Vec::new(),
            unnamed_locks: Vec::new(),
            environments: AtomicUsize::new(0),
        }
    }

    /// A protocol that holds each connect of the revision service, and then answers it with a
    /// service `revision` builds.
    pub fn holding_revision(
        revision: impl Fn() -> Arc<dyn Revision> + Send + Sync + 'static,
    ) -> Self {
        Self {
            environment_release: None,
            revision_release: Some(Semaphore::new(0)),
            revision: Some(Box::new(revision)),
            environment: EnvironmentConfig::default(),
            locks: Vec::new(),
            unnamed_locks: Vec::new(),
            environments: AtomicUsize::new(0),
        }
    }

    /// The protocol, answering each connect of the revision service with a service `revision`
    /// builds.
    pub fn serving_revision(
        self,
        revision: impl Fn() -> Arc<dyn Revision> + Send + Sync + 'static,
    ) -> Self {
        Self {
            revision: Some(Box::new(revision)),
            ..self
        }
    }

    /// The protocol, answering the environment request with `environment` and each connect of the
    /// lock service of a repository `locks` names with its service. Where `environment` advertises a
    /// lock endpoint, only a connect to it is answered.
    pub fn serving_locks(
        self,
        environment: EnvironmentConfig,
        locks: Vec<(RepositoryId, Arc<dyn Lock>)>,
    ) -> Self {
        Self {
            environment,
            locks,
            ..self
        }
    }

    /// The protocol, answering each connect of the lock service of a repository `locks` names, for a
    /// caller that sends no identity, with its service in place of the one
    /// [`Self::serving_locks`] names.
    pub fn serving_unnamed_locks(self, locks: Vec<(RepositoryId, Arc<dyn Lock>)>) -> Self {
        Self {
            unnamed_locks: locks,
            ..self
        }
    }

    /// Lets every held step go on, now and later. Call it once.
    pub fn release(&self) {
        for release in [&self.environment_release, &self.revision_release]
            .into_iter()
            .flatten()
        {
            release.add_permits(Semaphore::MAX_PERMITS);
        }
    }

    /// The environment requests the protocol has answered or holds.
    pub fn environment_requests(&self) -> usize {
        self.environments.load(Ordering::SeqCst)
    }
}

/// Waits for `release` to have a permit, where there is one to wait for.
async fn released(release: &Option<Semaphore>) {
    if let Some(release) = release {
        let _released = release.acquire().await.expect("the release stays open");
    }
}

#[async_trait]
impl Protocol for HeldProtocol {
    async fn storage(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        _: Partition,
        _: usize,
        _: &Arc<SuppliedCredentials>,
        _: CongestionAlgorithm,
    ) -> Result<Arc<dyn Storage>, ProtocolError> {
        Err(ProtocolError::from(Disconnected))
    }

    async fn revision(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        _: RepositoryId,
        _: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Revision>, ProtocolError> {
        released(&self.revision_release).await;
        self.revision
            .as_ref()
            .map(|revision| revision())
            .ok_or_else(|| ProtocolError::from(Disconnected))
    }

    async fn repository(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        _: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Repository>, ProtocolError> {
        Err(ProtocolError::from(Disconnected))
    }

    async fn admin(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        _: RepositoryId,
        _: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Admin>, ProtocolError> {
        Err(ProtocolError::from(Disconnected))
    }

    async fn lock(
        &self,
        _: Weak<Connection>,
        url: &str,
        _: &AuthEndpoint,
        identity: &str,
        repository: RepositoryId,
        _: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Lock>, ProtocolError> {
        if url != self.environment.lock_url(url) {
            return Err(ProtocolError::from(Disconnected));
        }
        let unnamed = self.unnamed_locks.iter().filter(|_| identity.is_empty());
        unnamed
            .chain(&self.locks)
            .find(|(served, _)| *served == repository)
            .map(|(_, lock)| lock.clone())
            .ok_or_else(|| ProtocolError::from(Disconnected))
    }

    async fn environment(
        &self,
        _: Weak<Connection>,
        _: &str,
    ) -> Result<Arc<dyn Environment>, ProtocolError> {
        self.environments.fetch_add(1, Ordering::SeqCst);
        released(&self.environment_release).await;
        Ok(Arc::new(Advertising(self.environment.clone())))
    }
}
