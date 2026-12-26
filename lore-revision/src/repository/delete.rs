// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore_error_set::prelude::*;

use super::RepositoryError;
use super::reference::remote_reference;
use crate::errors::NoRemote;
use crate::lore::RepositoryId;
use crate::lore::execution_context;
use crate::protocol;
use crate::runtime::check_cancelled;
use crate::runtime::no_cancel;
use crate::runtime::unless_cancelled;

/// Deletes a repository on a remote. `repository_url` is a full URL, or a bare name or ID on the
/// remote of the instance at the call's repository path.
///
/// A delete needs the remote, so under `--offline` it fails with `NoRemote` before it contacts
/// the remote.
///
/// A cancel of the call is taken before the connect to the remote, while the delete waits for the
/// connect and for the remote's repository service, and before the request to delete: the remote
/// is then as it was. From just before the request the delete takes no cancel, so a request sent
/// is answered and reported. A connect a cancelled call waited for runs to its end, and a later
/// call takes the connection it established.
pub async fn delete(repository_url: &str, identity: &str) -> Result<(), RepositoryError> {
    if execution_context().globals().offline() {
        let mut error = RepositoryError::from(NoRemote);
        error.push_context("repository delete needs the remote, and --offline is set");
        return Err(error);
    }

    let (remote_url, reference) = remote_reference(
        repository_url,
        execution_context().globals().repository_path(),
    )?;

    check_cancelled()?;
    let connection = protocol::connect_unless_cancelled(
        remote_url.as_str(),
        identity,
        RepositoryId::default(), /* No repository */
    )
    .await
    .forward_with::<RepositoryError, _>(|| {
        format!("Failed to connect to remote repository {remote_url}")
    })?;

    let repository_service = unless_cancelled(connection.repository())
        .await?
        .forward_with::<RepositoryError, _>(|| {
            format!("Failed to connect to remote repository {remote_url}")
        })?;

    let id = reference
        .resolve(repository_service.as_ref())
        .await
        .forward::<RepositoryError>("resolving the repository to delete")?;

    check_cancelled()?;
    let _deleting = no_cancel();
    if !execution_context().globals().dry_run() {
        repository_service
            .delete(id)
            .await
            .forward::<RepositoryError>("Failed to delete repository")?;
    }

    Ok(())
}

/// [`delete`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub extern "C" fn delete_stacked_in_debug<'a>(
    repository_url: &'a str,
    identity: &'a str,
) -> impl Future<Output = Result<(), RepositoryError>> + Send + 'a {
    delete(repository_url, identity)
}
