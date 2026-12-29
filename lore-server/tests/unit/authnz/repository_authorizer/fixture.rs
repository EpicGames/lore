// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The refusing authorizers that `repository_authorizer`'s tests and other modules' tests use, in
//! a module of its own so a unit test binary that doesn't hold `authnz`'s tests declares it alone.

use async_trait::async_trait;
use lore_base::types::RepositoryId;
use lore_server::authnz::repository_authorizer::Action;
use lore_server::authnz::repository_authorizer::*;
use tonic::Status;

/// Answers every check with the error it was built with, and enumerates
/// nothing.
pub struct RefusingAuthorizer(pub Status);

#[async_trait]
impl RepositoryAuthorizer for RefusingAuthorizer {
    async fn check_repository_access(
        &self,
        _token: Option<&VerifiedToken<'_>>,
        _repository_id: RepositoryId,
        _action: Action,
    ) -> Result<(), Status> {
        Err(self.0.clone())
    }
}

/// Answers the enumeration of a caller's grants with the error it was built with, and permits
/// every per-action check, so a caller that asks per action after the enumeration is permitted.
#[allow(dead_code)]
pub struct RefusingEnumeration(pub Status);

#[async_trait]
impl RepositoryAuthorizer for RefusingEnumeration {
    async fn check_repository_access(
        &self,
        _token: Option<&VerifiedToken<'_>>,
        _repository_id: RepositoryId,
        _action: Action,
    ) -> Result<(), Status> {
        Ok(())
    }

    async fn granted_actions(
        &self,
        _token: Option<&VerifiedToken<'_>>,
        _repository_id: RepositoryId,
    ) -> Result<Option<Grants>, Status> {
        Err(self.0.clone())
    }
}
