// What a merge and a cherry-pick carry out of the source revision's metadata.
//
// Each test drives the production primitives and reads the resulting revision's
// metadata back off its state, so what is asserted is what a reader of the
// revision sees.

#![allow(clippy::disallowed_methods)] // Test fixtures write to the filesystem outside the repo write-token discipline.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::commit;
use lore_revision::commit::CommitOptions;
use lore_revision::file;
use lore_revision::instance;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreString;
use lore_revision::lore::BranchId;
use lore_revision::lore::LORE_CONTEXT;
use lore_revision::lore::RepositoryId;
use lore_revision::lore::runtime;
use lore_revision::metadata;
use lore_revision::metadata::Metadata;
use lore_revision::metadata::MetadataEntries;
use lore_revision::metadata::MetadataInherit;
use lore_revision::metadata::MetadataType;
use lore_revision::node::NodeFlags;
use lore_revision::repository;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryWriteToken;
use lore_revision::stage;
use lore_revision::stage::StageOptions;
use lore_revision::state::State;

use crate::helper::*;

/// A key no lore build knows, standing in for one a review system attaches
/// through `lore revision metadata set`.
const THIRD_PARTY: &str = "crowd-status-checks";

/// The metadata the source revision carries, as a review system and an
/// earlier merge would have left it.
const SOURCE_KEYS: [(&str, &str); 6] = [
    (metadata::CHANGE_REQUEST, "CR-1234"),
    (metadata::REVIEWED_BY, "source.reviewer"),
    (metadata::CREATED_BY, "source.author"),
    (metadata::MERGED_BY, "source.merger"),
    (metadata::FAST_FORWARD_MERGE, "1"),
    (THIRD_PARTY, "green"),
];

/// Written by the merge itself, so finding it proves the revision carries
/// live metadata rather than none.
const MERGE_MESSAGE: &str = "merge feature into main";

/// Identity every operation below runs as. Without one the commit path
/// never writes `created-by` or `committed-by`.
const OPERATOR: &str = "operator@example.com";

/// `merge_start` and `cherry_pick` read the remote unless `globals.offline`
/// is set.
async fn offline_execution() -> Arc<lore_revision::interface::ExecutionContext> {
    let _ = test_store_create().await.expect("Failed to create stores");
    let execution = Arc::new(lore_revision::interface::ExecutionContext::new_client(
        lore_revision::interface::LoreGlobalArgs::default().set_offline(),
        lore_revision::relay::EventDispatcher::no_dispatch(),
    ));
    execution.set_user_id(OPERATOR).await;
    execution
}

struct Fixture {
    repository: Arc<RepositoryContext>,
    write_token: RepositoryWriteToken,
    repo_path: PathBuf,
    main_branch_id: BranchId,
    _tempdir: TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let repository_id = RepositoryId::from(uuid::Uuid::now_v7());
        let tempdir = generate_tempdir();
        let repo_path = tempdir.to_path_buf();
        std::fs::create_dir_all(repo_path.as_path()).expect("Create repo directory failed");

        let main_branch_id = BranchId::from(uuid::Uuid::now_v7());
        let write_token = repository::RepositoryWriteToken::acquire(repo_path.as_path()).await;
        let repository = repository::create_local(
            repo_path.as_path(),
            &write_token,
            repository_id,
            main_branch_id,
            branch::DEFAULT_DEFAULT_NAME.to_string(),
            repository::RepositoryConfig::default(),
            false,
        )
        .await
        .expect("Failed to initialize repository");

        Self {
            repository,
            write_token,
            repo_path,
            main_branch_id,
            _tempdir: tempdir,
        }
    }

    fn write_file(&self, relative: &str, content: &[u8]) {
        let absolute = self.repo_path.join(relative);
        if let Some(parent) = absolute.parent() {
            std::fs::create_dir_all(parent).expect("Failed to create parent dir");
        }
        let mut file = std::fs::File::options()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(absolute.as_path())
            .expect("Failed to open file");
        file.write_all(content).expect("Failed to write file");
    }

    fn delete_file(&self, relative: &str) {
        let _ = std::fs::remove_file(self.repo_path.join(relative));
    }

    async fn stage_all(&self) {
        file::stage::stage(
            self.repository.clone(),
            &self.write_token,
            LoreArray::from_vec(vec![LoreString::from(&self.repo_path)]),
            StageOptions {
                case_change: stage::StageCaseChange::Error,
                node_flags: NodeFlags::NoFlags,
                file_id: None,
                no_children: false,
                scan: true,
            },
        )
        .await
        .expect("Failed to stage repository");
    }

    async fn commit(&self, message: &str) -> Hash {
        commit::commit_boxed(
            self.repository.clone(),
            &self.write_token,
            CommitOptions {
                message: message.to_string(),
                link_messages: std::collections::HashMap::new(),
                link: None,
                layer_messages: std::collections::HashMap::new(),
                layer: None,
            },
        )
        .await
        .expect("Failed to commit revision")
    }

    async fn stage_and_commit(&self, message: &str) -> Hash {
        self.stage_all().await;
        self.commit(message).await
    }

    /// Attach [`SOURCE_KEYS`] to the staged state.
    async fn set_source_metadata(&self) {
        let keys: Vec<&[u8]> = SOURCE_KEYS.iter().map(|(key, _)| key.as_bytes()).collect();
        let values: Vec<&[u8]> = SOURCE_KEYS
            .iter()
            .map(|(_, value)| value.as_bytes())
            .collect();
        let formats = vec![MetadataType::String; SOURCE_KEYS.len()];
        metadata::set::set_revision_boxed(
            self.repository.clone(),
            &self.write_token,
            &keys,
            &values,
            &formats,
        )
        .await
        .expect("Failed to set revision metadata");
    }

    async fn create_branch(&self, name: &str) -> BranchId {
        branch::create::create(
            self.repository.clone(),
            &self.write_token,
            name.to_string(),
            None,
            String::new(),
            None,
            false,
        )
        .await
        .expect("Failed to create branch");
        let (_revision, branch_id) =
            lore_revision::instance::load_current_anchor_boxed(&self.repository)
                .await
                .expect("Failed to load current anchor after branch create");
        branch_id
    }

    async fn switch_to(&self, branch_id: BranchId, revision: Hash) {
        lore_revision::instance::store_current_anchor_branch(&self.repository, branch_id)
            .await
            .expect("Failed to store anchor branch");
        lore_revision::instance::store_current_anchor(&self.repository, revision)
            .await
            .expect("Failed to store anchor revision");
    }

    /// The revision's metadata, `None` when it carries none.
    async fn metadata_of(&self, revision: Hash) -> Option<Metadata> {
        let state = State::deserialize(self.repository.clone(), revision)
            .await
            .expect("Failed to deserialize revision state");
        let hash = state.metadata_hash();
        if hash.is_zero() {
            return None;
        }
        Some(
            Metadata::deserialize(self.repository.clone(), hash)
                .await
                .expect("Failed to deserialize revision metadata"),
        )
    }
}

/// Read `key` off a revision, `None` when absent.
fn string_key(metadata: &Option<Metadata>, key: &str) -> Option<String> {
    metadata
        .as_ref()
        .and_then(|metadata| metadata.get_string(key).ok())
        .map(str::to_string)
}

/// Merge a feature branch whose tip carries [`SOURCE_KEYS`] into main under
/// `inherit`, answering the merge revision's metadata.
async fn merge_scenario(inherit: MetadataInherit) -> Option<Metadata> {
    let fixture = Fixture::new().await;
    let feature_branch = fixture.feature_branch_off_main().await;
    let merged = fixture
        .merge_start(feature_branch, inherit, MetadataEntries::default(), false)
        .await;
    fixture.metadata_of(merged).await
}

/// String metadata entries holding `pairs`.
fn string_entries(pairs: &[(&str, &str)]) -> MetadataEntries {
    MetadataEntries::new(
        LoreArray::from_vec(
            pairs
                .iter()
                .map(|(key, _)| LoreString::from(*key))
                .collect(),
        ),
        LoreArray::from_vec(
            pairs
                .iter()
                .map(|(_, value)| LoreString::from(*value))
                .collect(),
        ),
        LoreArray::from_vec(vec![MetadataType::String; pairs.len()]),
    )
    .expect("string entries of matching lengths")
}

/// Entries a caller sets on a merge: a merger other than [`OPERATOR`], a change request other
/// than the one [`SOURCE_KEYS`] holds, and a key the merge never writes.
const CALLER_KEYS: [(&str, &str); 3] = [
    (metadata::MERGED_BY, "caller.merger"),
    (metadata::CHANGE_REQUEST, "CR-9"),
    (THIRD_PARTY, "caller-checks"),
];

/// Asserts that `merged` holds [`CALLER_KEYS`] and the merge's own message.
fn assert_holds_caller_keys(merged: &Option<Metadata>) {
    for (key, value) in CALLER_KEYS {
        assert_eq!(string_key(merged, key).as_deref(), Some(value), "{key}");
    }
    assert_eq!(
        string_key(merged, metadata::MESSAGE).as_deref(),
        Some(MERGE_MESSAGE),
        "the merge revision keeps the keys the commit writes"
    );
}

impl Fixture {
    /// Commits a base on main and a feature branch off it whose tip carries [`SOURCE_KEYS`], and
    /// returns to main at the base, answering the feature branch.
    async fn feature_branch_off_main(&self) -> BranchId {
        self.write_file("base.txt", b"base\n");
        let base_revision = self.stage_and_commit("base").await;

        let feature_branch = self.create_branch("feature").await;
        self.write_file("feature.txt", b"feature\n");
        self.stage_all().await;
        self.set_source_metadata().await;
        self.commit("feature work").await;

        self.switch_to(self.main_branch_id, base_revision).await;
        self.delete_file("feature.txt");
        feature_branch
    }

    /// Starts a merge of `source` into the current branch with [`MERGE_MESSAGE`].
    async fn merge_start(
        &self,
        source: BranchId,
        inherit: MetadataInherit,
        entries: MetadataEntries,
        no_commit: bool,
    ) -> Hash {
        self.try_merge_start(
            source,
            inherit,
            entries,
            (no_commit, branch::merge::MergeScope::MainOnly),
        )
        .await
        .expect("merge_start failed")
    }

    /// [`Self::merge_start`] with `scope`, answering the merge's error.
    async fn try_merge_start(
        &self,
        source: BranchId,
        inherit: MetadataInherit,
        entries: MetadataEntries,
        (no_commit, scope): (bool, branch::merge::MergeScope),
    ) -> Result<Hash, branch::merge::MergeError> {
        Box::pin(branch::merge::merge_start(
            self.repository.clone(),
            &self.write_token,
            source,
            branch::merge::MergeStartOptions {
                message: MERGE_MESSAGE.to_string(),
                link_messages: std::collections::HashMap::new(),
                no_commit,
                scope,
                inherit_metadata: inherit,
                metadata: entries,
            },
        ))
        .await
    }
}

/// An inherit list naming nothing carries nothing, so none of the source
/// revision's provenance reaches the merge revision.
#[tokio::test]
async fn a_merge_does_not_inherit_the_source_revision_attribution() {
    let execution = offline_execution().await;

    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let merged = Box::pin(merge_scenario(MetadataInherit::default())).await;

            assert_eq!(
                string_key(&merged, metadata::MESSAGE).as_deref(),
                Some(MERGE_MESSAGE),
                "the merge revision must carry its own metadata"
            );
            assert_eq!(
                string_key(&merged, metadata::MERGED_BY).as_deref(),
                Some(OPERATOR),
                "a merge records the operator as merger"
            );
            assert_eq!(
                string_key(&merged, metadata::CREATED_BY).as_deref(),
                Some(OPERATOR),
                "an uncarried created-by falls to the committer"
            );
            for (key, value) in SOURCE_KEYS {
                assert_ne!(
                    string_key(&merged, key).as_deref(),
                    Some(value),
                    "{key} must not be carried by an inherit list that names nothing"
                );
            }
        }))
        .await
        .expect("test task panicked");
}

/// A named key reaches the merge revision. Everything unnamed is dropped,
/// third-party keys included — the list governs both alike.
#[tokio::test]
async fn a_merge_carries_only_the_keys_the_caller_names() {
    let execution = offline_execution().await;

    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let merged = Box::pin(merge_scenario(MetadataInherit::from_keys([
                metadata::CHANGE_REQUEST,
            ])))
            .await;

            assert_eq!(
                string_key(&merged, metadata::CHANGE_REQUEST).as_deref(),
                Some("CR-1234"),
                "a named key must reach the merge revision"
            );
            assert_eq!(
                string_key(&merged, THIRD_PARTY),
                None,
                "an unnamed third-party key must not be carried"
            );
            assert_eq!(
                string_key(&merged, metadata::REVIEWED_BY),
                None,
                "an unnamed lore key must not be carried either"
            );
        }))
        .await
        .expect("test task panicked");
}

/// The sentinel carries keys lore does not know, and is still bounded by
/// the reserved sets.
#[tokio::test]
async fn the_sentinel_carries_third_party_keys_but_never_attribution() {
    let execution = offline_execution().await;

    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let merged = Box::pin(merge_scenario(MetadataInherit::All)).await;

            assert_eq!(
                string_key(&merged, THIRD_PARTY).as_deref(),
                Some("green"),
                "the sentinel must carry a third-party key"
            );
            assert_eq!(
                string_key(&merged, metadata::CHANGE_REQUEST).as_deref(),
                Some("CR-1234"),
                "the sentinel must carry the change request"
            );
            assert_ne!(
                string_key(&merged, metadata::MERGED_BY).as_deref(),
                Some("source.merger"),
                "the sentinel must not forward the source revision's merger"
            );
            assert_eq!(
                string_key(&merged, metadata::FAST_FORWARD_MERGE),
                None,
                "the sentinel must not forward a claim about another revision"
            );
        }))
        .await
        .expect("test task panicked");
}

/// `created-by` names the origin of the work rather than the operation, so
/// an inherit list may carry it and the commit leaves it as it arrived.
#[tokio::test]
async fn an_inherited_created_by_survives_the_commit() {
    let execution = offline_execution().await;

    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let merged = Box::pin(merge_scenario(MetadataInherit::from_keys([
                metadata::CREATED_BY,
            ])))
            .await;

            assert_eq!(
                string_key(&merged, metadata::CREATED_BY).as_deref(),
                Some("source.author"),
                "a carried created-by must not be replaced by the committer"
            );
        }))
        .await
        .expect("test task panicked");
}

/// A cherry-pick reaches the same filter, and records `cherry-picked-from`
/// after it, so the key naming the operation survives.
#[tokio::test]
async fn a_cherry_pick_does_not_inherit_the_source_revision_attribution() {
    let execution = offline_execution().await;

    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let fixture = Fixture::new().await;

            fixture.write_file("base.txt", b"base\n");
            let base_revision = fixture.stage_and_commit("base").await;
            let main_branch = fixture.main_branch_id;

            let _feature_branch = fixture.create_branch("feature").await;
            fixture.write_file("feature.txt", b"feature\n");
            fixture.stage_all().await;
            fixture.set_source_metadata().await;
            let feature_revision = fixture.commit("feature work").await;

            fixture.switch_to(main_branch, base_revision).await;
            fixture.delete_file("feature.txt");

            let picked = lore_revision::revision::cherry_pick::cherry_pick_boxed(
                fixture.repository.clone(),
                &fixture.write_token,
                feature_revision,
                lore_revision::revision::cherry_pick::CherryPickOptions {
                    message: "cherry-pick feature work".to_string(),
                    no_commit: false,
                    inherit_metadata: MetadataInherit::default(),
                },
            )
            .await
            .expect("cherry_pick failed");

            let metadata = fixture.metadata_of(picked).await;

            for (key, value) in SOURCE_KEYS {
                assert_ne!(
                    string_key(&metadata, key).as_deref(),
                    Some(value),
                    "{key} must not be carried onto a cherry-pick that names nothing"
                );
            }

            assert_eq!(
                string_key(&metadata, metadata::MERGED_BY),
                None,
                "a cherry-pick is not a merge and records no merger"
            );

            let picked_from = metadata
                .as_ref()
                .and_then(|metadata| metadata.get_hash(metadata::CHERRY_PICKED_FROM).ok());
            assert_eq!(
                picked_from,
                Some(feature_revision),
                "the cherry-pick must record the revision it picked"
            );
        }))
        .await
        .expect("test task panicked");
}

/// Origin values a restart must refuse: one of a hash's width under
/// another type, a `Hash` entry too short to be one, and the zero hash.
const UNREADABLE_ORIGINS: [(&[u8], MetadataType); 3] = [
    (b"cccccccccccccccccccccccccccccccc", MetadataType::String),
    (b"short", MetadataType::Hash),
    (&[0; 32], MetadataType::Hash),
];

/// The file the restart scenarios change and restart.
const RESTARTED_FILE: &str = "feature.txt";

impl Fixture {
    /// Leave a cherry-pick of a feature revision in progress on main.
    async fn cherry_pick_in_progress(&self) {
        self.write_file("base.txt", b"base\n");
        let base_revision = self.stage_and_commit("base").await;

        self.create_branch("feature").await;
        self.write_file(RESTARTED_FILE, b"feature\n");
        let feature_revision = self.stage_and_commit("feature work").await;

        self.switch_to(self.main_branch_id, base_revision).await;
        self.delete_file(RESTARTED_FILE);

        lore_revision::revision::cherry_pick::cherry_pick_boxed(
            self.repository.clone(),
            &self.write_token,
            feature_revision,
            lore_revision::revision::cherry_pick::CherryPickOptions {
                message: String::new(),
                no_commit: true,
                inherit_metadata: MetadataInherit::default(),
            },
        )
        .await
        .expect("cherry_pick failed");
    }

    /// Leave a revert of the revision that added [`RESTARTED_FILE`] in progress.
    async fn revert_in_progress(&self) {
        self.write_file("base.txt", b"base\n");
        self.stage_and_commit("base").await;
        self.write_file(RESTARTED_FILE, b"feature\n");
        let reverted_revision = self.stage_and_commit("feature work").await;

        lore_revision::revision::revert::revert_boxed(
            self.repository.clone(),
            &self.write_token,
            reverted_revision,
            lore_revision::revision::revert::RevertOptions {
                message: String::new(),
                no_commit: true,
            },
        )
        .await
        .expect("revert failed");
    }

    /// Replace `key` on the staged state, as `lore revision metadata set` does.
    async fn overwrite_staged_key(&self, key: &str, value: &[u8], format: MetadataType) {
        metadata::set::set_revision_boxed(
            self.repository.clone(),
            &self.write_token,
            &[key.as_bytes()],
            &[value],
            &[format],
        )
        .await
        .expect("Failed to set revision metadata");
    }

    fn restarted_paths(&self) -> LoreArray<LoreString> {
        LoreArray::from_vec(vec![LoreString::from(&self.repo_path.join(RESTARTED_FILE))])
    }

    async fn cherry_pick_restart(&self) -> Result<(), branch::merge::MergeError> {
        lore_revision::revision::cherry_pick::cherry_pick_restart_boxed(
            self.repository.clone(),
            &self.write_token,
            self.restarted_paths(),
        )
        .await
    }

    async fn revert_restart(&self) -> Result<(), branch::merge::MergeError> {
        lore_revision::revision::revert::revert_restart_boxed(
            self.repository.clone(),
            &self.write_token,
            self.restarted_paths(),
        )
        .await
    }
}

#[tokio::test]
async fn a_cherry_pick_restart_reads_the_origin_the_cherry_pick_wrote() {
    let execution = offline_execution().await;

    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let fixture = Fixture::new().await;
            fixture.cherry_pick_in_progress().await;

            fixture
                .cherry_pick_restart()
                .await
                .expect("restart with the origin the cherry-pick wrote");
        }))
        .await
        .expect("test task panicked");
}

/// Without a readable origin there is nothing to restart from, so the
/// restart fails rather than restarting against an empty revision.
#[tokio::test]
async fn a_cherry_pick_restart_refuses_an_unreadable_origin() {
    let execution = offline_execution().await;

    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            for (value, format) in UNREADABLE_ORIGINS {
                let fixture = Fixture::new().await;
                fixture.cherry_pick_in_progress().await;
                fixture
                    .overwrite_staged_key(metadata::CHERRY_PICKED_FROM, value, format)
                    .await;

                let result = fixture.cherry_pick_restart().await;

                assert!(
                    result.as_ref().is_err_and(|err| err.is_internal()),
                    "restart with {format:?} origin {value:?} must fail, got {result:?}"
                );
            }
        }))
        .await
        .expect("test task panicked");
}

#[tokio::test]
async fn a_revert_restart_reads_the_origin_the_revert_wrote() {
    let execution = offline_execution().await;

    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let fixture = Fixture::new().await;
            fixture.revert_in_progress().await;

            fixture
                .revert_restart()
                .await
                .expect("restart with the origin the revert wrote");
        }))
        .await
        .expect("test task panicked");
}

/// As [`a_cherry_pick_restart_refuses_an_unreadable_origin`], for revert.
#[tokio::test]
async fn a_revert_restart_refuses_an_unreadable_origin() {
    let execution = offline_execution().await;

    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            for (value, format) in UNREADABLE_ORIGINS {
                let fixture = Fixture::new().await;
                fixture.revert_in_progress().await;
                fixture
                    .overwrite_staged_key(metadata::REVERTED_FROM, value, format)
                    .await;

                let result = fixture.revert_restart().await;

                assert!(
                    result.as_ref().is_err_and(|err| err.is_internal()),
                    "restart with {format:?} origin {value:?} must fail, got {result:?}"
                );
            }
        }))
        .await
        .expect("test task panicked");
}

/// A merge that commits on its own sets the caller's entries on the merge revision, a merger
/// included, over the merger it records.
#[tokio::test]
async fn a_merge_that_commits_sets_the_callers_metadata_over_the_merger() {
    let execution = offline_execution().await;

    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let fixture = Fixture::new().await;
            let feature_branch = fixture.feature_branch_off_main().await;

            let merged = fixture
                .merge_start(
                    feature_branch,
                    MetadataInherit::default(),
                    string_entries(&CALLER_KEYS),
                    false,
                )
                .await;

            assert_holds_caller_keys(&fixture.metadata_of(merged).await);
        }))
        .await
        .expect("test task panicked");
}

/// A caller's entry replaces the value an inherit list carries under the same key.
#[tokio::test]
async fn a_callers_metadata_wins_over_an_inherited_key() {
    let execution = offline_execution().await;

    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let fixture = Fixture::new().await;
            let feature_branch = fixture.feature_branch_off_main().await;

            let merged = fixture
                .merge_start(
                    feature_branch,
                    MetadataInherit::All,
                    string_entries(&CALLER_KEYS),
                    false,
                )
                .await;

            let merged = fixture.metadata_of(merged).await;
            assert_holds_caller_keys(&merged);
            assert_eq!(
                string_key(&merged, metadata::REVIEWED_BY).as_deref(),
                Some("source.reviewer"),
                "a key the caller does not set is still carried"
            );
        }))
        .await
        .expect("test task panicked");
}

/// A merge staged without committing holds the caller's entries, and the commit that follows
/// records them, with its own committer written over the caller's.
#[tokio::test]
async fn a_merge_staged_without_committing_keeps_the_callers_metadata_for_the_commit() {
    let execution = offline_execution().await;

    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let fixture = Fixture::new().await;
            let feature_branch = fixture.feature_branch_off_main().await;

            let [merger, change_request, checks] = CALLER_KEYS;
            fixture
                .merge_start(
                    feature_branch,
                    MetadataInherit::default(),
                    string_entries(&[
                        merger,
                        change_request,
                        checks,
                        (metadata::COMMITTED_BY, "caller.committer"),
                    ]),
                    true,
                )
                .await;
            let merged = fixture
                .metadata_of(fixture.commit(MERGE_MESSAGE).await)
                .await;

            assert_holds_caller_keys(&merged);
            assert_eq!(
                string_key(&merged, metadata::COMMITTED_BY).as_deref(),
                Some(OPERATOR),
                "the commit writes its own committer over the caller's"
            );
        }))
        .await
        .expect("test task panicked");
}

/// A merge stopped by a conflict holds the caller's entries, and the commit after the conflict
/// is resolved records them.
#[tokio::test]
async fn a_merge_stopped_by_a_conflict_keeps_the_callers_metadata_for_the_commit() {
    const FILE: &str = "shared.txt";

    let execution = offline_execution().await;

    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let fixture = Fixture::new().await;
            fixture.write_file(FILE, b"base\n");
            let base_revision = fixture.stage_and_commit("base").await;
            let feature_branch = fixture.create_branch("feature").await;
            fixture.write_file(FILE, b"feature\n");
            fixture.stage_and_commit("feature change").await;
            fixture
                .switch_to(fixture.main_branch_id, base_revision)
                .await;
            fixture.write_file(FILE, b"main\n");
            fixture.stage_and_commit("main change").await;

            let staged = fixture
                .merge_start(
                    feature_branch,
                    MetadataInherit::default(),
                    string_entries(&CALLER_KEYS),
                    false,
                )
                .await;
            assert!(
                State::deserialize(fixture.repository.clone(), staged)
                    .await
                    .expect("the staged merge loads")
                    .is_conflict(),
                "the merge stops on the conflict"
            );
            branch::merge::merge_resolve_theirs(
                fixture.repository.clone(),
                &fixture.write_token,
                LoreArray::from_vec(vec![LoreString::from(&fixture.repo_path.join(FILE))]),
            )
            .await
            .expect("merge_resolve_theirs failed");
            let merged = fixture.commit(MERGE_MESSAGE).await;

            assert_holds_caller_keys(&fixture.metadata_of(merged).await);
        }))
        .await
        .expect("test task panicked");
}

/// A commit sets the caller's entries over the keys it writes itself.
#[tokio::test]
async fn a_commit_sets_the_callers_metadata_over_the_keys_it_writes() {
    let execution = offline_execution().await;

    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let fixture = Fixture::new().await;
            fixture.write_file("base.txt", b"base\n");
            fixture.stage_all().await;

            let committed = commit::commit_with_metadata_boxed(
                fixture.repository.clone(),
                &fixture.write_token,
                CommitOptions::new("base".to_string()),
                string_entries(&[
                    (metadata::COMMITTED_BY, "caller.committer"),
                    (THIRD_PARTY, "caller-checks"),
                ]),
            )
            .await
            .expect("Failed to commit revision");

            let committed = fixture.metadata_of(committed).await;
            assert_eq!(
                string_key(&committed, metadata::COMMITTED_BY).as_deref(),
                Some("caller.committer")
            );
            assert_eq!(
                string_key(&committed, THIRD_PARTY).as_deref(),
                Some("caller-checks")
            );
        }))
        .await
        .expect("test task panicked");
}

/// A merge whose metadata the caller's entries take over the size limit is refused as `Oversized`
/// before it writes the working tree or stages the merge, of the main repository alone or of the
/// whole instance.
#[tokio::test]
async fn a_merge_with_metadata_over_the_size_limit_is_refused_before_it_writes() {
    const VALUE_SIZE: usize = 100_000;

    let execution = offline_execution().await;

    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let fixture = Fixture::new().await;
            let feature_branch = fixture.feature_branch_off_main().await;
            let staged = instance::load_staged_revision(&fixture.repository)
                .await
                .expect("the staged anchor loads");

            let value = "v".repeat(VALUE_SIZE);
            let keys: Vec<String> = (0..=metadata::METADATA_MAX_SIZE / VALUE_SIZE)
                .map(|index| format!("caller-{index}"))
                .collect();
            let pairs: Vec<(&str, &str)> = keys
                .iter()
                .map(|key| (key.as_str(), value.as_str()))
                .collect();
            for scope in [
                branch::merge::MergeScope::MainOnly,
                branch::merge::MergeScope::All,
            ] {
                let refused = fixture
                    .try_merge_start(
                        feature_branch,
                        MetadataInherit::default(),
                        string_entries(&pairs),
                        (false, scope.clone()),
                    )
                    .await;

                assert!(
                    refused.as_ref().is_err_and(|err| err.is_oversized()),
                    "{scope:?}: {refused:?}"
                );
                assert_eq!(
                    instance::load_staged_revision(&fixture.repository)
                        .await
                        .expect("the staged anchor loads"),
                    staged,
                    "{scope:?}"
                );
                assert!(!fixture.repo_path.join("feature.txt").exists(), "{scope:?}");
            }
        }))
        .await
        .expect("test task panicked");
}

/// The longest value of the key `caller` that the metadata of a merge revision staged on `branch`
/// by [`OPERATOR`], carrying no key, holds within the size limit.
fn longest_staged_value(branch: BranchId) -> usize {
    let fits = |length: usize| {
        let mut staged = Metadata::new();
        staged.set_branch(branch).expect("the branch is set");
        staged
            .set_string(metadata::MERGED_BY, OPERATOR)
            .expect("the merger is set");
        staged
            .set_string("caller", &"v".repeat(length))
            .is_ok_and(|()| staged.check_size().is_ok())
    };
    let (mut fitting, mut over) = (0, metadata::METADATA_MAX_SIZE);
    while fitting + 1 < over {
        let length = fitting.midpoint(over);
        if fits(length) {
            fitting = length;
        } else {
            over = length;
        }
    }
    fitting
}

/// A merge whose metadata fits the size limit as staged, but not with the keys the commit the
/// merge makes writes, is refused as `Oversized` before it writes the working tree or stages the
/// merge, of the main repository alone or of the whole instance. Staged without committing, the
/// same merge is not refused.
#[tokio::test]
async fn a_merge_whose_commit_takes_its_metadata_over_the_size_limit_is_refused_before_it_writes() {
    let execution = offline_execution().await;

    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let fixture = Fixture::new().await;
            let feature_branch = fixture.feature_branch_off_main().await;
            let staged = instance::load_staged_revision(&fixture.repository)
                .await
                .expect("the staged anchor loads");
            let value = "v".repeat(longest_staged_value(fixture.main_branch_id));

            for scope in [
                branch::merge::MergeScope::MainOnly,
                branch::merge::MergeScope::All,
            ] {
                let refused = fixture
                    .try_merge_start(
                        feature_branch,
                        MetadataInherit::default(),
                        string_entries(&[("caller", &value)]),
                        (false, scope.clone()),
                    )
                    .await;

                assert!(
                    refused.as_ref().is_err_and(|err| err.is_oversized()),
                    "{scope:?}: {refused:?}"
                );
                assert_eq!(
                    instance::load_staged_revision(&fixture.repository)
                        .await
                        .expect("the staged anchor loads"),
                    staged,
                    "{scope:?}"
                );
                assert!(!fixture.repo_path.join("feature.txt").exists(), "{scope:?}");
            }

            fixture
                .merge_start(
                    feature_branch,
                    MetadataInherit::default(),
                    string_entries(&[("caller", &value)]),
                    true,
                )
                .await;
            assert!(fixture.repo_path.join("feature.txt").exists());
        }))
        .await
        .expect("test task panicked");
}
