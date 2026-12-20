// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The refusing authorizer of `repository_authorizer`'s tests, which the tests of other modules use
//! too, in a module of its own so a unit test binary that doesn't hold `authnz`'s tests declares it
//! alone.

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
