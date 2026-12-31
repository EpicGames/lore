// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The messages a lock command gives for an entry the causal lock service denies, or grants under
//! advisory policy where strict policy would deny it.
use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt::Write;
use std::sync::Arc;

use futures::StreamExt;
use lore_base::timestamp;
use lore_proto::lore::lock::v1;

use super::route::NoEntry;
use crate::branch;
use crate::lock::file::acquire::LoreLockFileNotAcquiredReason;
use crate::lore::BranchId;
use crate::lore::Hash;
use crate::lore::RepositoryId;
use crate::repository::RepositoryContext;
use crate::revision::DEFAULT_HISTORY_WALK_CONCURRENCY;
use crate::scope;
use crate::scope::ScopeId;
use crate::state::State;

/// The indent of a denial message's line that continues the line above it.
const CONTINUED: &str = "                ";

/// What the messages of one command's denials read from its repositories, each read once a
/// command however many denials name it: scope names, branch names and chain latests.
#[derive(Default)]
pub struct DenialReads {
    scope_names: HashMap<(RepositoryId, ScopeId), String>,
    branch_names: HashMap<(RepositoryId, BranchId), String>,
    chain_latests: HashMap<(RepositoryId, Hash), ChainLatest>,
}

/// One read the messages of a command's denials make in a repository.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Read {
    /// A scope's name.
    Scope(ScopeId),
    /// A branch's name.
    Branch(BranchId),
    /// What a chain latest's revision says: where, by whom and when it was created.
    Latest(Hash),
}

/// What one [`Read`] read.
enum Done {
    Scope(ScopeId, String),
    Branch(BranchId, String),
    Latest(Hash, ChainLatest),
}

/// The reads [`why_denied`] makes for the denial `reason` that `result` reports, in `scope`.
pub fn reads_for(
    reason: LoreLockFileNotAcquiredReason,
    result: &v1::EntryResult,
    scope: ScopeId,
) -> [Option<Read>; 2] {
    match reason {
        LoreLockFileNotAcquiredReason::ChainBehind
        | LoreLockFileNotAcquiredReason::Indeterminate => [
            Some(Read::Scope(scope)),
            Some(Read::Latest(Hash::from(result.latest.as_ref()))),
        ],
        LoreLockFileNotAcquiredReason::NotInBranch
        | LoreLockFileNotAcquiredReason::NotUnmergeable => [None, None],
        _ if result.holder.is_empty() => [None, None],
        _ => [
            Some(Read::Branch(BranchId::from(result.holder.as_ref()))),
            None,
        ],
    }
}

impl DenialReads {
    /// Reads each of `wanted`, in `repository`, that `self` doesn't hold, once however often it
    /// is named, at most [`DEFAULT_HISTORY_WALK_CONCURRENCY`] at once, and keeps what it read.
    pub async fn read_all(&mut self, repository: &Arc<RepositoryContext>, mut wanted: Vec<Read>) {
        wanted.sort_unstable();
        wanted.dedup();
        let id = repository.id;
        wanted.retain(|read| match *read {
            Read::Scope(scope) => !self.scope_names.contains_key(&(id, scope)),
            Read::Branch(branch) => !self.branch_names.contains_key(&(id, branch)),
            Read::Latest(latest) => !self.chain_latests.contains_key(&(id, latest)),
        });
        if wanted.is_empty() {
            return;
        }
        let mut reads = std::pin::pin!(
            futures::stream::iter(wanted)
                .map(|read| read_one(repository, read))
                .buffer_unordered(DEFAULT_HISTORY_WALK_CONCURRENCY)
        );
        while let Some(done) = reads.next().await {
            match done {
                Done::Scope(scope, name) => {
                    self.scope_names.insert((id, scope), name);
                }
                Done::Branch(branch, name) => {
                    self.branch_names.insert((id, branch), name);
                }
                Done::Latest(latest, read) => {
                    self.chain_latests.insert((id, latest), read);
                }
            }
        }
    }

    /// The name of `scope` of `repository`, or its id where its record can't be read.
    async fn scope_name(&mut self, repository: &Arc<RepositoryContext>, scope: ScopeId) -> String {
        let key = (repository.id, scope);
        if let Some(name) = self.scope_names.get(&key) {
            return name.clone();
        }
        let name = match scope::get(repository.clone(), scope).await {
            Ok(Some(found)) => found.name,
            _ => scope.to_string(),
        };
        self.scope_names.insert(key, name.clone());
        name
    }

    /// The name of `branch` of `repository`, as [`branch::display_name`] gives it.
    pub async fn branch_name(
        &mut self,
        repository: &Arc<RepositoryContext>,
        branch: BranchId,
    ) -> String {
        let key = (repository.id, branch);
        if let Some(name) = self.branch_names.get(&key) {
            return name.clone();
        }
        let name = branch::display_name(repository.clone(), branch).await;
        self.branch_names.insert(key, name.clone());
        name
    }

    /// What the metadata of revision `latest` of `repository` says, as [`ChainLatest::read`]
    /// reads it.
    async fn chain_latest(
        &mut self,
        repository: &Arc<RepositoryContext>,
        latest: Hash,
    ) -> &ChainLatest {
        match self.chain_latests.entry((repository.id, latest)) {
            Entry::Occupied(read) => read.into_mut(),
            Entry::Vacant(slot) => slot.insert(ChainLatest::read(repository, latest).await),
        }
    }
}

/// What `read` reads in `repository`.
async fn read_one(repository: &Arc<RepositoryContext>, read: Read) -> Done {
    match read {
        Read::Scope(scope) => Done::Scope(scope, scope_name(repository, scope).await),
        Read::Branch(branch) => Done::Branch(
            branch,
            branch::display_name(repository.clone(), branch).await,
        ),
        Read::Latest(latest) => Done::Latest(latest, ChainLatest::read(repository, latest).await),
    }
}

/// The name of `scope` of `repository`, or its id where its record can't be read, as
/// [`DenialReads::scope_name`] reads it. That method reads it inline rather than through this,
/// which would add this future's frame to the future of every message that names a scope.
async fn scope_name(repository: &Arc<RepositoryContext>, scope: ScopeId) -> String {
    match scope::get(repository.clone(), scope).await {
        Ok(Some(found)) => found.name,
        _ => scope.to_string(),
    }
}

/// The message for the denial `reason` that `result` reports for `path`, in `scope` of
/// `repository`: `cannot acquire lock on <path> — ` and the reason [`why_denied`] gives.
pub async fn denial_message(
    reads: &mut DenialReads,
    repository: &Arc<RepositoryContext>,
    scope: ScopeId,
    path: &str,
    reason: LoreLockFileNotAcquiredReason,
    result: &v1::EntryResult,
) -> String {
    let reason = why_denied(reads, repository, scope, path, reason, result).await;
    format!("cannot acquire lock on {path} — {reason}")
}

/// The lines a denial of `path` for contention ends with where the caller's own lock on branch
/// `holder` is what it meets: the command that moves it to the branch the acquisition is for, which
/// `branch` names where it isn't the one the instance is on.
pub fn move_suggestion(holder: &str, branch: &str, path: &str) -> String {
    let named = if branch.is_empty() {
        String::new()
    } else {
        format!(" --branch {}", argument(branch))
    };
    format!(
        "\n  to move it:   lore lock acquire --from {}{named} {}\n{CONTINUED}from the root of the \
         repository",
        argument(holder),
        argument(path)
    )
}

/// `word` as one argument of a command a message names: as it is where it holds nothing a shell
/// reads otherwise, and else in double quotes, with what a POSIX shell reads inside them escaped.
pub fn argument(word: &str) -> Cow<'_, str> {
    let plain = |c: char| c.is_alphanumeric() || "_-./+:@,=%".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        return Cow::Borrowed(word);
    }
    let mut quoted = String::with_capacity(word.len() + 2);
    quoted.push('"');
    for c in word.chars() {
        if matches!(c, '"' | '\\' | '$' | '`') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    Cow::Owned(quoted)
}

/// Why the lock on `path` is denied for `reason`, as `result` reports it, in `scope` of
/// `repository`. The chain latest's revision and the holder branch are read through `reads`, on
/// the remote where the instance doesn't hold them, and a read that fails leaves its part of the
/// reason out. A reason the server doesn't answer with reads as contention.
pub async fn why_denied(
    reads: &mut DenialReads,
    repository: &Arc<RepositoryContext>,
    scope: ScopeId,
    path: &str,
    reason: LoreLockFileNotAcquiredReason,
    result: &v1::EntryResult,
) -> String {
    match reason {
        LoreLockFileNotAcquiredReason::ChainBehind => {
            let scope_name = reads.scope_name(repository, scope).await;
            let latest = Hash::from(result.latest.as_ref());
            let created = reads.chain_latest(repository, latest).await;
            let mut message = format!(
                "the branch is behind on this file in scope \
                 '{scope_name}'\n  chain latest: {latest}{}\n  scope:        {scope_name}\n",
                created.describe()
            );
            match &created.branch {
                Some(branch) if branch.archived => {
                    let _ = write!(
                        message,
                        "  suggested:    lore branch merge {}, by id, as branch {} is archived\n\
                         {CONTINUED}then push the merge — it needs no lock",
                        branch.id, branch.name
                    );
                }
                Some(branch) => {
                    let _ = write!(
                        message,
                        "  suggested:    lore branch merge {}\n{CONTINUED}then push the merge — it \
                         needs no lock",
                        branch.name
                    );
                }
                None => message.push_str(
                    "  suggested:    merge the branch that holds the chain latest, then push the \
                     merge — it needs no lock",
                ),
            }
            message
        }
        LoreLockFileNotAcquiredReason::Indeterminate => {
            let scope_name = reads.scope_name(repository, scope).await;
            let latest = Hash::from(result.latest.as_ref());
            let created = reads.chain_latest(repository, latest).await;
            format!(
                "the branch's history of this file can't be placed \
                 ahead of or behind its chain latest in scope '{scope_name}'\n  chain latest: \
                 {latest}{}\n  scope:        {scope_name}\n  to lock it:   ask a repository \
                 Owner or Admin to run lore lock acquire --override-indeterminate --owner <you> \
                 {path}\n{CONTINUED}or adopt the chain latest's content on the branch and \
                 acquire again",
                created.describe()
            )
        }
        LoreLockFileNotAcquiredReason::NotInBranch => {
            String::from("the branch doesn't have the file")
        }
        LoreLockFileNotAcquiredReason::NotUnmergeable => {
            String::from("the file isn't unmergeable, and only unmergeable files take causal locks")
        }
        _ if result.holder.is_empty() => {
            String::from("the lock service didn't grant it; acquire again")
        }
        _ => {
            let holder = BranchId::from(result.holder.as_ref());
            let holder_name = reads.branch_name(repository, holder).await;
            format!(
                "{} holds its lock on branch {holder_name}",
                result.holder_owner
            )
        }
    }
}

/// The message for a path the client found no entry for, as `NOT_IN_BRANCH`.
pub fn no_entry_message(path: &str, why: &NoEntry) -> String {
    match why {
        NoEntry::Unfollowed { mount, pin } => format!(
            "cannot acquire lock on {path} — it's behind the link at {mount}, pinned to revision \
             {pin}, which doesn't follow the branch, so the linked repository has no branch to \
             hold its lock"
        ),
        NoEntry::NotInRevision => {
            format!("cannot acquire lock on {path} — the instance's revision doesn't have the file")
        }
    }
}

/// The message for a granted entry of `path` whose lock the confirm didn't take, for `reason`: its
/// reservation lapsed, or its lock didn't move.
pub fn not_confirmed_message(path: &str, reason: LoreLockFileNotAcquiredReason) -> String {
    if reason == LoreLockFileNotAcquiredReason::NotMoved {
        return format!(
            "cannot acquire lock on {path} — its lock didn't move, as the branch it was moved \
             from no longer holds it in the same session; to lock the file, acquire it by its path"
        );
    }
    format!(
        "cannot acquire lock on {path} — its reservation lapsed or was released before the \
         acquisition confirmed it; acquire again"
    )
}

/// The branch a chain latest's revision was created on.
struct CreatedOn {
    id: BranchId,
    name: String,
    archived: bool,
}

/// What a message says about a chain latest's revision: where, by whom and when it was created.
#[derive(Default)]
struct ChainLatest {
    branch: Option<CreatedOn>,
    author: Option<String>,
    timestamp: u64,
}

impl ChainLatest {
    /// What the metadata of revision `latest` of `repository`, and of the branch it names, says.
    async fn read(repository: &Arc<RepositoryContext>, latest: Hash) -> Self {
        let Ok(state) = State::deserialize(repository.clone(), latest).await else {
            return Self::default();
        };
        let Ok(metadata) = state.revision_metadata(repository.clone()).await else {
            return Self::default();
        };
        let branch = match branch::metadata(repository.clone(), metadata.branch).await {
            Ok(branch_metadata) => Some(CreatedOn {
                id: metadata.branch,
                name: branch::name(&branch_metadata)
                    .map_or_else(|_| metadata.branch.to_string(), str::to_owned),
                archived: branch::is_archived(&branch_metadata),
            }),
            Err(_) => None,
        };
        Self {
            branch,
            author: metadata.created_by.or(metadata.committed_by),
            timestamp: metadata.timestamp,
        }
    }

    /// ` (created on <branch> by <author>, <date>)`, of what is known.
    fn describe(&self) -> String {
        let mut described = String::new();
        if let Some(branch) = &self.branch {
            let _ = write!(described, "created on {}", branch.name);
        }
        if let Some(author) = &self.author {
            if !described.is_empty() {
                described.push(' ');
            }
            let _ = write!(described, "by {author}");
        }
        if let Some(date) = i64::try_from(self.timestamp)
            .ok()
            .filter(|millis| *millis > 0)
            .and_then(timestamp::from_unix_millis)
        {
            if !described.is_empty() {
                described.push_str(", ");
            }
            described.push_str(&timestamp::date(date));
        }
        if described.is_empty() {
            return described;
        }
        format!(" ({described})")
    }
}
