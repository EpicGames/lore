// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Forced creates of a branch under a name another branch has: the error of each that can't archive
//! that branch, and the creates that go through. The forced creates of a name a stopped restore
//! left are in `races`.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use lore_base::error::DeleteDefault;
use lore_base::error::DeleteProtected;
use lore_base::error::Disconnected;
use lore_base::error::NotAuthorized;
use lore_base::error::NotFound;
use lore_base::error::SlowDown;
use lore_base::types::BranchPoint;
use lore_base::types::Hash;
use lore_error_set::FfiError;
use lore_error_set::Internal;
use lore_revision::branch;
use lore_revision::branch::create::CreateError;
use lore_revision::instance::load_current_anchor_boxed;
use lore_revision::instance::store_current_anchor_branch;
use lore_revision::lore::BranchId;
use lore_revision::repository;
use lore_revision::repository::RemoteState;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryMetadata;
use lore_revision::test_util::BranchStep;
use lore_revision::test_util::step_branch_writes;
use lore_storage::KeyType;
use lore_storage::StoreError;
use lore_storage::test_util::StoreCall;
use lore_transport::Connection;
use lore_transport::ProtocolError;
use tokio::sync::Notify;
use tokio::sync::mpsc;

use super::failing_nth_load;
use super::recording_hook;
use crate::helper::TempDir;
use crate::helper::committed_repository;
use crate::helper::create_branch_on_instance;
use crate::race_fixture::branch_id;
use crate::race_fixture::create_on;
use crate::race_fixture::mapped;
use crate::race_fixture::with_execution;
use crate::refusal::BranchQueryAnswer;
use crate::refusal::RefusingRevision;
use crate::refusal::reopened_hooked;
use crate::refusal::reopened_over;

/// The name the forced creates create a branch under.
const FEATURE: &str = "feature";

/// A committed instance on its default branch, which holds the branch [`FEATURE`] too, and the
/// repository's metadata, as a clone does.
struct Instance {
    repository: Arc<RepositoryContext>,
    tempdir: TempDir,
    /// The ID of the branch [`FEATURE`].
    feature: BranchId,
}

impl Instance {
    async fn new() -> Self {
        let (repository, tempdir) = committed_repository("", &[]).await;
        let (_, main) = load_current_anchor_boxed(&repository)
            .await
            .expect("the committed revision is current");
        let metadata = repository::metadata_store(
            repository.clone(),
            RepositoryMetadata {
                name: "repository".to_string(),
                description: String::new(),
                default_branch: main,
                default_branch_name: branch::DEFAULT_DEFAULT_NAME.to_string(),
                creator: "creator".to_string(),
                created: 1,
            },
        )
        .await
        .expect("storing the repository's metadata");
        repository::metadata_store_hash(repository.clone(), metadata)
            .await
            .expect("naming the repository's metadata");
        create_branch_on_instance(&repository, FEATURE, None, "", false)
            .await
            .expect("an unclaimed name is created");
        store_current_anchor_branch(&repository, main)
            .await
            .expect("the instance returns to its default branch");
        let feature = mapped(&repository, FEATURE)
            .await
            .expect("the instance holds the branch");
        Self {
            repository,
            tempdir,
            feature,
        }
    }

    /// The instance, opened again over a remote in the state `remote`.
    fn over(&self, remote: RemoteState) -> Arc<RepositoryContext> {
        reopened_over(&self.repository, self.tempdir.path(), remote)
    }

    /// The instance, opened again over a remote whose revision service is `service`.
    fn served_by(&self, service: RefusingRevision) -> Arc<RepositoryContext> {
        self.over(RemoteState::Connected(Connection::detached_revision(
            Vec::new(),
            Ok(()),
            self.repository.id,
            Arc::new(service),
        )))
    }

    /// The revision service of a remote that holds the branch [`FEATURE`] live as the instance does,
    /// and answers its delete with `delete`.
    async fn holding_remote(&self, delete: Result<(), ProtocolError>) -> RefusingRevision {
        let metadata = branch::metadata_hash(self.repository.clone(), self.feature)
            .await
            .expect("the branch has metadata");
        RefusingRevision {
            delete: Some(delete),
            ..RefusingRevision::answering(BranchQueryAnswer::Live(self.feature, metadata))
        }
    }

    /// Asserts that the branch [`FEATURE`] is live as it was made, and `current` the instance's
    /// current branch.
    async fn assert_unchanged(&self, current: BranchId, case: &str) {
        let (_, on) = load_current_anchor_boxed(&self.repository)
            .await
            .expect("the instance has an anchor");
        assert_eq!(on, current, "{case}: the current branch");
        assert_eq!(
            mapped(&self.repository, FEATURE).await,
            Some(self.feature),
            "{case}: the branch keeps its name"
        );
        assert!(!self.feature_is_archived().await, "{case}");
    }

    /// Whether the metadata of the branch that had the name [`FEATURE`] first says it is archived.
    async fn feature_is_archived(&self) -> bool {
        let metadata = branch::metadata(self.repository.clone(), self.feature)
            .await
            .expect("the branch keeps its metadata");
        metadata.get_u64(branch::ARCHIVED).is_ok() && metadata.get_u64(branch::RESTORED).is_err()
    }
}

/// Creates a branch named `name` in `repository`, forced, under `id` where one is given.
async fn force_create(
    repository: &Arc<RepositoryContext>,
    name: &str,
    id: Option<BranchId>,
) -> Result<(), CreateError> {
    create_branch_on_instance(repository, name, id, "", true).await
}

/// The code `created` failed with, `None` where it succeeded.
fn code(created: Result<(), CreateError>) -> Option<i32> {
    created.err().map(|err| err.ffi_code())
}

/// A forced create of the name of a branch no archive takes fails with the code of the archive's
/// refusal, not as if it hadn't been forced: of the current branch, of the default branch, and of a
/// protected one, also where the create names that branch by its ID too, which a restored branch
/// answers with its own spelling of the name. The branch and the instance stay as they are.
#[tokio::test]
async fn a_forced_create_over_a_branch_no_archive_takes_fails_with_the_refusal() {
    Box::pin(with_execution(async {
        let instance = Instance::new().await;
        let repository = &instance.repository;
        let (_, main) = load_current_anchor_boxed(repository)
            .await
            .expect("the instance has an anchor");

        store_current_anchor_branch(repository, instance.feature)
            .await
            .expect("the instance moves to the branch");
        let current = force_create(repository, FEATURE, None).await;
        assert!(
            matches!(&current, Err(CreateError::DeleteCurrent(refused)) if refused.branch == FEATURE),
            "got {current:?}"
        );
        let default = force_create(repository, branch::DEFAULT_DEFAULT_NAME, None).await;
        assert_eq!(code(default), Some(DeleteDefault::FFI_CODE));
        assert_eq!(
            mapped(repository, branch::DEFAULT_DEFAULT_NAME).await,
            Some(main)
        );
        instance
            .assert_unchanged(instance.feature, "on the branch")
            .await;

        store_current_anchor_branch(repository, main)
            .await
            .expect("the instance returns to its default branch");
        branch::delete(repository.clone(), instance.feature)
            .await
            .expect("the branch is archived");
        create_on(repository, instance.feature, FEATURE, Vec::new())
            .await
            .expect("the branch is restored");
        branch::protect(repository.clone(), instance.feature)
            .await
            .expect("the branch is protected");
        for (name, id) in [
            (FEATURE, None),
            (FEATURE, Some(instance.feature)),
            ("Feature", Some(instance.feature)),
        ] {
            let protected = force_create(repository, name, id).await;
            assert_eq!(
                code(protected),
                Some(DeleteProtected::FFI_CODE),
                "{name} {id:?}"
            );
        }
        instance.assert_unchanged(main, "protected").await;
    }))
    .await;
}

/// A forced create whose archive fails to write to the local store, as it stamps the branch's
/// metadata or releases its name, fails with the write's error, and a repeat once the store takes
/// writes creates the branch.
#[tokio::test]
async fn a_forced_create_whose_archive_fails_to_write_fails_with_the_write() {
    Box::pin(with_execution(async {
        for written in [KeyType::BranchMetadata, KeyType::BranchId] {
            let instance = Instance::new().await;
            let failing = Arc::new(AtomicBool::new(true));
            let fails = failing.clone();
            let repository = reopened_hooked(
                &instance.repository,
                instance.tempdir.path(),
                move |call, _, key_type| {
                    if call == StoreCall::CompareAndSwap
                        && key_type == written
                        && fails.load(Ordering::SeqCst)
                    {
                        return Err(StoreError::from(Disconnected));
                    }
                    Ok(())
                },
            );

            let created = force_create(&repository, FEATURE, None).await;

            assert_eq!(code(created), Some(Disconnected::FFI_CODE), "{written:?}");
            assert_eq!(
                mapped(&repository, FEATURE).await,
                Some(instance.feature),
                "{written:?}"
            );
            failing.store(false, Ordering::SeqCst);
            force_create(&repository, FEATURE, None)
                .await
                .unwrap_or_else(|err| panic!("{written:?}: the store takes writes: {err:?}"));
        }
    }))
    .await;
}

/// A forced create that fails to read a branch's metadata, whichever of its reads fails, those of
/// its archive included, either creates the branch without what it read or fails with an error that
/// reports neither a missing branch nor an existing one.
#[tokio::test]
async fn a_forced_create_reports_no_failed_metadata_read_as_a_missing_or_existing_branch() {
    Box::pin(with_execution(async {
        let instance = Instance::new().await;
        let (calls, hook) = recording_hook();
        let recording = reopened_hooked(&instance.repository, instance.tempdir.path(), hook);
        force_create(&recording, FEATURE, None)
            .await
            .expect("no read fails");
        let reads = calls
            .lock()
            .expect("the recorded calls")
            .iter()
            .filter(|&&made| made == (StoreCall::Load, KeyType::BranchMetadata))
            .count();
        assert!(reads > 0, "a forced create reads branch metadata");

        for nth in 0..reads {
            let instance = Instance::new().await;
            let armed = Arc::new(AtomicBool::new(true));
            let failing = reopened_hooked(
                &instance.repository,
                instance.tempdir.path(),
                failing_nth_load(KeyType::BranchMetadata, armed, nth),
            );
            let created = code(force_create(&failing, FEATURE, None).await);

            let replaced = mapped(&instance.repository, FEATURE).await != Some(instance.feature);
            assert!(
                match created {
                    None => replaced,
                    Some(code) => [Disconnected::FFI_CODE, Internal::FFI_CODE].contains(&code),
                },
                "read {nth}: got {created:?}, replaced {replaced}"
            );
        }
    }))
    .await;
}

/// A forced create whose archive the remote refuses, or that loses the remote part way, fails with
/// that error where the remote still has the branch, which the instance then holds live again. The
/// failure of the local archive comes first where both fail.
#[tokio::test]
async fn a_forced_create_the_remote_keeps_the_branch_from_fails_with_the_remotes_error() {
    Box::pin(with_execution(async {
        for (failure, expected) in [
            (ProtocolError::from(NotAuthorized), NotAuthorized::FFI_CODE),
            (ProtocolError::from(Disconnected), Disconnected::FFI_CODE),
            (ProtocolError::from(SlowDown), SlowDown::FFI_CODE),
            (ProtocolError::internal("refused"), Internal::FFI_CODE),
        ] {
            let instance = Instance::new().await;
            let (_, main) = load_current_anchor_boxed(&instance.repository)
                .await
                .expect("the instance has an anchor");
            let remote = instance.holding_remote(Err(failure.clone())).await;
            let created = force_create(&instance.served_by(remote), FEATURE, None).await;
            assert_eq!(code(created), Some(expected), "{failure:?}");
            instance
                .assert_unchanged(main, &format!("{failure:?}"))
                .await;

            branch::protect(instance.repository.clone(), instance.feature)
                .await
                .expect("the branch is protected");
            let remote = instance.holding_remote(Err(failure.clone())).await;
            let both = force_create(&instance.served_by(remote), FEATURE, None).await;
            assert_eq!(
                code(both),
                Some(DeleteProtected::FFI_CODE),
                "{failure:?}: the local archive fails too"
            );
        }
    }))
    .await;
}

/// A forced create that archives the branch in the local store goes through without a remote, with
/// one that archives the branch or doesn't hold it, with one that can't be reached, and with one
/// that is lost before it answers either the archive or the lookup of the name.
#[tokio::test]
async fn a_forced_create_that_finds_the_name_free_goes_through_whatever_the_remote_archived() {
    Box::pin(with_execution(async {
        assert_goes_through("no remote", async |instance: &Instance| {
            instance.over(RemoteState::Offline)
        })
        .await;
        assert_goes_through("unreachable", async |instance: &Instance| {
            instance.over(RemoteState::Failed(Disconnected.into()))
        })
        .await;
        assert_goes_through("lost", async |instance: &Instance| {
            instance.served_by(RefusingRevision {
                delete: Some(Err(Disconnected.into())),
                ..RefusingRevision::answering(BranchQueryAnswer::Disconnected)
            })
        })
        .await;
        assert_goes_through("archives it", async |instance: &Instance| {
            instance.served_by(instance.holding_remote(Ok(())).await)
        })
        .await;
        assert_goes_through("holds none", async |instance: &Instance| {
            instance.served_by(RefusingRevision {
                delete: Some(Err(NotFound.into())),
                ..RefusingRevision::holding_none()
            })
        })
        .await;
    }))
    .await;
}

/// Asserts that a forced create of [`FEATURE`] in the context `open` makes of a new instance creates
/// the branch, makes it current and archives the old one.
async fn assert_goes_through(
    case: &str,
    open: impl AsyncFnOnce(&Instance) -> Arc<RepositoryContext>,
) {
    let instance = Instance::new().await;
    let repository = open(&instance).await;

    force_create(&repository, FEATURE, None)
        .await
        .unwrap_or_else(|err| panic!("{case}: the name is free: {err:?}"));

    let created = mapped(&repository, FEATURE).await;
    assert!(
        created.is_some_and(|created| created != instance.feature),
        "{case}: got {created:?}"
    );
    let (_, current) = load_current_anchor_boxed(&repository)
        .await
        .expect("the instance has an anchor");
    assert_eq!(Some(current), created, "{case}: the current branch");
    assert!(instance.feature_is_archived().await, "{case}");
}

/// A forced create that fails for another branch than the one it archives fails with
/// `BranchAlreadyExists` naming what is in its way: one under the ID of a live branch of another
/// name, also where the remote can't be reached to archive the branch that has the name, and one that
/// finds its branch archived, and the name taken, by another instance as it archives. Where the
/// remote can't be reached either, that last one fails with the remote archive's error.
#[tokio::test]
async fn a_forced_create_another_branch_stands_in_the_way_of_reports_that_branch() {
    Box::pin(with_execution(async {
        let instance = Instance::new().await;
        create_branch_on_instance(&instance.repository, "live", None, "", false)
            .await
            .expect("an unclaimed name is created");
        let live = mapped(&instance.repository, "live").await;
        let unreachable = instance.over(RemoteState::Failed(Disconnected.into()));

        let under_live = force_create(&unreachable, FEATURE, live).await;

        assert!(
            matches!(&under_live, Err(CreateError::BranchAlreadyExists(held)) if held.branch == "live"),
            "got {under_live:?}"
        );

        let instance = Instance::new().await;
        let taken = branch_id(7);
        let raced = Box::pin(force_create_while_another_instance_replaces(
            &instance,
            &instance.repository,
            taken,
        ))
        .await;

        assert!(
            matches!(&raced, Err(CreateError::BranchAlreadyExists(held)) if held.branch == FEATURE),
            "got {raced:?}"
        );
        assert_eq!(mapped(&instance.repository, FEATURE).await, Some(taken));

        let instance = Instance::new().await;
        let unreachable = instance.over(RemoteState::Failed(Disconnected.into()));
        let raced = Box::pin(force_create_while_another_instance_replaces(
            &instance,
            &unreachable,
            taken,
        ))
        .await;
        assert_eq!(code(raced), Some(Disconnected::FFI_CODE));
    }))
    .await;
}

/// Creates a branch named [`FEATURE`] in `repository`, a context of `instance`, forced, while
/// another instance over its stores archives the branch that has the name and creates the branch
/// `taken` under it: once the archive of the forced create has read the metadata of the branch it
/// archives.
async fn force_create_while_another_instance_replaces(
    instance: &Instance,
    repository: &Arc<RepositoryContext>,
    taken: BranchId,
) -> Result<(), CreateError> {
    let (reached, mut steps) = mpsc::unbounded_channel();
    let resume = Arc::new(Notify::new());
    let mut create = std::pin::pin!(step_branch_writes(
        reached,
        resume.clone(),
        force_create(repository, FEATURE, None),
    ));
    loop {
        let step = tokio::select! {
            created = &mut create => return created,
            Some(step) = steps.recv() => step,
        };
        if step == BranchStep::ArchiveMetadataRead {
            branch::delete(instance.repository.clone(), instance.feature)
                .await
                .expect("the other instance archives the branch");
            let point = BranchPoint {
                branch: branch_id(9),
                revision: Hash::from([9; 32]),
            };
            create_on(&instance.repository, taken, FEATURE, vec![point])
                .await
                .expect("the name is free");
        }
        resume.notify_one();
    }
}
