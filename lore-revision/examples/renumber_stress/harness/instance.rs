// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#![allow(clippy::disallowed_methods)] // The harness reads and edits the working tree directly.

//! A repository on a working tree of its own, offline, driven through the library's commands:
//! stage, commit, branch create and switch, merge and resolve, as the CLI drives them.

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use lore_base::test_util::TempDir;
use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::branch::merge::MergeError;
use lore_revision::commit;
use lore_revision::commit::CommitError;
use lore_revision::commit::CommitOptions;
use lore_revision::file;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::interface::LoreString;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::metadata::MetadataInherit;
use lore_revision::relay::EventDispatcher;
use lore_revision::repository;
use lore_revision::repository::BranchSwitchOptions;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryWriteToken;
use lore_revision::stage::StageCaseChange;
use lore_revision::stage::StageOptions;
use lore_revision::state::State;

use super::observe::Observed;

/// The execution a run's commands are scoped in: offline, with no events dispatched.
pub fn execution() -> Arc<ExecutionContext> {
    Arc::new(ExecutionContext::new_client_with_user_id(
        LoreGlobalArgs::default().set_offline(),
        EventDispatcher::no_dispatch(),
        "renumber-stress".to_string(),
    ))
}

/// A repository on a working tree of its own, its stores in the tree's `.lore` directory.
pub struct Instance {
    pub repository: Arc<RepositoryContext>,
    pub write_token: RepositoryWriteToken,
    pub path: PathBuf,
    _directory: TempDir,
}

impl Instance {
    /// Creates a repository in a directory of its own, named for `name`, with no revision yet.
    /// Called inside the run's execution scope.
    pub async fn create(name: &str) -> Instance {
        let directory = TempDir::new(&format!("{name}-"));
        let path = directory.to_path_buf();
        let main = BranchId::from(uuid::Uuid::now_v7());
        let write_token = RepositoryWriteToken::acquire(&path).await;
        let repository = repository::create_local(
            &path,
            &write_token,
            RepositoryId::from(uuid::Uuid::now_v7()),
            main,
            branch::DEFAULT_DEFAULT_NAME.to_string(),
            repository::RepositoryConfig::default(),
            false,
        )
        .await
        .expect("Failed to create the repository");
        Instance {
            repository,
            write_token,
            path,
            _directory: directory,
        }
    }

    /// Writes `content` to the file at `path`, creating its directories.
    pub fn write(&self, path: &str, content: &str) {
        let absolute = self.path.join(path);
        std::fs::create_dir_all(absolute.parent().expect("A parent directory"))
            .expect("Failed to create the directory");
        std::fs::write(&absolute, content.as_bytes()).expect("Failed to write the file");
    }

    /// Removes the file or the directory at `path`.
    pub fn remove(&self, path: &str) {
        let absolute = self.path.join(path);
        if absolute.is_dir() {
            std::fs::remove_dir_all(absolute).expect("Failed to remove the directory");
        } else {
            std::fs::remove_file(absolute).expect("Failed to remove the file");
        }
    }

    /// Moves the file or directory at `from` to `to` in the working tree and stages the move.
    pub async fn stage_move(&self, from: &str, to: &str) {
        let (from, to) = (self.path.join(from), self.path.join(to));
        std::fs::create_dir_all(to.parent().expect("A parent directory"))
            .expect("Failed to create the directory");
        std::fs::rename(&from, &to).expect("Failed to move");
        file::stage::stage_move_boxed_in_debug(
            self.repository.clone(),
            &self.write_token,
            from.to_string_lossy().into_owned(),
            to.to_string_lossy().into_owned(),
            stage_options(),
        )
        .await
        .expect("Failed to stage the move");
    }

    /// Moves the file at `from` to `to` in the working tree and marks the move dirty, staging
    /// nothing.
    pub async fn dirty_move(&self, from: &str, to: &str) {
        let (from, to) = (self.path.join(from), self.path.join(to));
        std::fs::create_dir_all(to.parent().expect("A parent directory"))
            .expect("Failed to create the directory");
        std::fs::rename(&from, &to).expect("Failed to move");
        file::dirty::dirty_move_stacked_in_debug(
            self.repository.clone(),
            from.to_string_lossy().into_owned(),
            to.to_string_lossy().into_owned(),
        )
        .await
        .expect("Failed to mark the move dirty");
    }

    /// Stages everything the working tree changed.
    pub async fn stage_all(&self) {
        file::stage::stage_boxed_in_debug(
            self.repository.clone(),
            &self.write_token,
            LoreArray::from_vec(vec![LoreString::from(self.path.as_path())]),
            stage_options(),
        )
        .await
        .expect("Failed to stage");
    }

    /// Commits what is staged, answering the revision.
    pub async fn commit(&self, message: &str) -> Result<Hash, CommitError> {
        commit::commit_boxed(
            self.repository.clone(),
            &self.write_token,
            CommitOptions::new(message.to_string()),
        )
        .await
    }

    /// Creates branch `name` at the current revision and switches to it.
    pub async fn create_branch(&self, name: &str) {
        let token = self
            .repository
            .try_write_token()
            .expect("The repository was opened for writing");
        branch::create::create_stacked_in_debug(
            self.repository.clone(),
            token,
            name.to_string(),
            None,
            String::new(),
            None,
            false,
        )
        .await
        .expect("Failed to create the branch");
    }

    /// Switches to branch `name`, writing its latest revision to the working tree.
    pub async fn switch_to(&self, name: &str) {
        repository::branch_switch_boxed_in_debug(
            self.repository.clone(),
            &self.write_token,
            name.to_string(),
            BranchSwitchOptions {
                signature: None,
                local: true,
                reset: false,
                search_nearest: false,
                bare: false,
            },
        )
        .await
        .expect("Failed to switch branch");
    }

    /// The current revision.
    pub async fn current(&self) -> Hash {
        lore_revision::instance::load_current_anchor_boxed(&self.repository)
            .await
            .expect("Failed to load the current revision")
            .0
    }

    /// The tree of `revision`.
    pub async fn state(&self, revision: Hash) -> Arc<State> {
        State::deserialize(self.repository.clone(), revision)
            .await
            .expect("Failed to read the revision")
    }

    /// What `revision`, a revision or a staged revision, stores.
    pub async fn observe(&self, revision: Hash) -> Observed {
        let state = self.state(revision).await;
        super::observe::observe(&self.repository, &state).await
    }

    /// The staged revision, if one is stored.
    pub async fn staged(&self) -> Option<Hash> {
        lore_revision::instance::load_staged_revision(&self.repository)
            .await
            .expect("Failed to load the staged revision")
    }

    /// Merges branch `name` into the current one, leaving the merge staged, and answers what the
    /// merge answers.
    pub async fn merge_staged(&self, name: &str) -> Result<Hash, MergeError> {
        let source = branch::resolve_stacked_in_debug(self.repository.clone(), name)
            .await
            .expect("Failed to resolve the branch to merge")
            .id;
        branch::merge::merge_start_boxed_in_debug(
            self.repository.clone(),
            &self.write_token,
            source,
            branch::merge::MergeStartOptions {
                message: "Merge".to_string(),
                link_messages: std::collections::HashMap::new(),
                no_commit: true,
                scope: branch::merge::MergeScope::MainOnly,
                inherit_metadata: MetadataInherit::default(),
                metadata: Default::default(),
            },
        )
        .await
    }

    /// Resolves the conflicts at `paths` keeping the current branch's side.
    pub async fn resolve_mine(&self, paths: &[String]) {
        if paths.is_empty() {
            return;
        }
        branch::merge::merge_resolve_mine_boxed_in_debug(
            self.repository.clone(),
            &self.write_token,
            self.named(paths),
        )
        .await
        .expect("Failed to resolve the conflicts as mine");
    }

    /// Resolves the conflicts at `paths` taking the merged branch's side.
    pub async fn resolve_theirs(&self, paths: &[String]) {
        if paths.is_empty() {
            return;
        }
        branch::merge::merge_resolve_theirs_boxed_in_debug(
            self.repository.clone(),
            &self.write_token,
            self.named(paths),
        )
        .await
        .expect("Failed to resolve the conflicts as theirs");
    }

    /// Resolves the conflicts at `paths` as the working tree holds them, as a plain
    /// `lore branch merge resolve <path>` does.
    pub async fn resolve(&self, paths: &[String]) {
        if paths.is_empty() {
            return;
        }
        branch::merge::branch_merge_resolve_boxed_in_debug(
            self.repository.clone(),
            &self.write_token,
            self.named(paths),
        )
        .await
        .expect("Failed to resolve the conflicts as the working tree holds them");
    }

    /// `paths`, below the working tree, as a command names them.
    fn named(&self, paths: &[String]) -> LoreArray<LoreString> {
        LoreArray::from_vec(
            paths
                .iter()
                .map(|path| LoreString::from(self.path.join(path).as_path()))
                .collect(),
        )
    }

    /// The files of the working tree, the control directory left out, with their content.
    pub fn working_tree(&self) -> BTreeMap<String, String> {
        let mut tree = BTreeMap::new();
        walk(&self.path, &self.path, &mut tree);
        tree
    }
}

/// The options every stage of the harness takes: a scan, and a name changed only in case taken as
/// a rename.
fn stage_options() -> StageOptions {
    StageOptions {
        case_change: StageCaseChange::Rename,
        scan: true,
        ..Default::default()
    }
}

/// Adds every file below `directory` to `tree` by its path from `root`.
fn walk(root: &Path, directory: &Path, tree: &mut BTreeMap<String, String>) {
    let entries = std::fs::read_dir(directory).expect("Failed to list a directory");
    for entry in entries {
        let entry = entry.expect("Failed to read a directory entry");
        let path = entry.path();
        if path.file_name().is_some_and(|name| name == ".lore") {
            continue;
        }
        if path.is_dir() {
            walk(root, &path, tree);
        } else {
            let relative = path
                .strip_prefix(root)
                .expect("A path below the root")
                .to_string_lossy()
                .replace('\\', "/");
            let content = std::fs::read_to_string(&path).unwrap_or_default();
            tree.insert(relative, content);
        }
    }
}
