// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The scope of a branch as an instance knows it, and the event that reports it.

use std::sync::Arc;

use lore_base::types::BranchPoint;
use serde::Serialize;

use super::BranchError;
use super::local_inherited_scope;
use super::local_known_scope;
use crate::event::LoreEvent;
use crate::interface::LoreString;
use crate::lore::BranchId;
use crate::lore_debug;
use crate::repository::RepositoryContext;
use crate::runtime::execution_context;
use crate::scope;
use crate::scope::ScopeId;
use crate::util::serde::u8_as_bool;

/// Event data reported with the scope of a branch.
#[repr(C)]
#[derive(
    Clone, PartialEq, Debug, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchScopeEventData {
    /// Branch identifier.
    pub branch: BranchId,
    /// Identifier of the branch's scope.
    pub scope: ScopeId,
    /// Name of the scope: `default` for the default scope, and otherwise the name the remote
    /// answered, empty where the name is unknown, as offline, or the scope is archived.
    pub name: LoreString,
    /// Set where the branch isn't on the remote yet and the scope is the one it inherits from its
    /// parent branch.
    #[serde(with = "u8_as_bool")]
    pub inherited: u8,
}

/// The scope of `branch`, whose stack is `stack`, as the local store knows it, and whether it is
/// inherited: the scope the branch's local metadata records, or the default scope where it records
/// none and the remote holds the branch ([`local_known_scope`]), and otherwise the scope it
/// inherits ([`local_inherited_scope`]).
///
/// # Errors
///
/// A local read that fails.
pub async fn local_scope(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    stack: &[BranchPoint],
) -> Result<(ScopeId, bool), BranchError> {
    if let Some(scope) = local_known_scope(repository.clone(), branch).await? {
        return Ok((scope, false));
    }
    Ok((local_inherited_scope(repository, stack).await?, true))
}

/// The name of `scope` in the repository of `repository`: `default` for the default scope, and for
/// another the name the remote answers, empty for an archived scope. Best effort, and empty where
/// the command runs offline or with local data alone, or the remote can't answer.
pub async fn scope_name(repository: &RepositoryContext, scope: ScopeId) -> String {
    if scope == scope::default_scope_id(repository.id) {
        return scope::DEFAULT_NAME.to_string();
    }
    if execution_context().globals().offline_or_local() {
        return String::new();
    }
    match scope::remote::get(repository, scope).await {
        Ok(scope) => scope.name,
        Err(err) => {
            lore_debug!("Failed to look up the name of scope {scope}: {err}");
            String::new()
        }
    }
}

/// Sends [`LoreEvent::BranchScope`] for `branch` of the repository of `repository` in `scope`,
/// named `name`, inherited where `inherited` is set. The default scope is named `default`
/// whatever `name` holds.
pub fn send_branch_scope(
    repository: &RepositoryContext,
    branch: BranchId,
    scope: ScopeId,
    name: &str,
    inherited: bool,
) {
    let name = if scope == scope::default_scope_id(repository.id) {
        scope::DEFAULT_NAME
    } else {
        name
    };
    LoreEvent::BranchScope(LoreBranchScopeEventData {
        branch,
        scope,
        name: name.into(),
        inherited: u8::from(inherited),
    })
    .send();
}

/// Sends [`LoreEvent::BranchScope`] for `branch`, whose stack is `stack`, with `remote`, the scope
/// the remote holds the branch in, where set, and otherwise its scope as the local store knows it
/// ([`local_scope`]), named as [`scope_name`] names it. Best effort: a local read that fails sends
/// nothing.
pub async fn report_scope(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    remote: Option<ScopeId>,
    stack: &[BranchPoint],
) {
    let (scope, inherited) = match remote {
        Some(scope) => (scope, false),
        None => match local_scope(repository.clone(), branch, stack).await {
            Ok(local) => local,
            Err(err) => {
                lore_debug!("Failed to read the scope of branch {branch}: {err}");
                return;
            }
        },
    };
    let name = scope_name(repository, scope).await;
    send_branch_scope(repository, branch, scope, &name, inherited);
}
