// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! What an SWFS operation handed a revision to hold notes for its thaw to describe: the paths the
//! target changes, read from the two revisions' diff alone, with the local changes the
//! modified-file record holds refused, kept or overwritten as the hold asks.
// Each test drives an operation over its mount resources and two revisions, whose future is
// larger than the library's threshold; a test runs it once.
#![allow(clippy::large_futures)]
// The fixtures write the files a mount holds directly, as a user would.
#![allow(clippy::disallowed_methods)]
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::test_util::TempDir;
use lore_revision::fs::filesystem_provider::FsError;
use lore_revision::fs::filesystem_provider::HoldOptions;
use lore_revision::fs::swfs::api_interface::SwfsInterface;
use lore_revision::fs::swfs::filesystem::SwfsOperation;
use lore_revision::fs::swfs::frozen_files::FrozenSnapshot;
use lore_revision::fs::swfs::mount_resources::MountResources;
use lore_revision::fs::swfs::paths::MountPath;
use lore_revision::instance::store_current_anchor;
use lore_revision::lore::RepositoryId;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;

use super::fake_frozen::FakeFrozen;
use super::listing_fixture::created;
use super::listing_fixture::deleted;
use super::listing_fixture::written;
use crate::fs::filesystem_provider::test_store_create;
use crate::helper::TestRepository;
use crate::helper::test_commit_tree;
use crate::helper::test_file_write;
use crate::helper::test_repository_create;

/// The first revision the fixture commits, which an operation's mount serves when a hold begins.
const BEFORE: &[(&str, &[u8])] = &[
    ("changed.txt", b"old"),
    ("removed.txt", b"gone"),
    ("dir/kept.txt", b"kept"),
    ("dir/removed.txt", b"gone too"),
];

/// What a hold from the first revision to the second, which changes `changed.txt`, removes
/// `removed.txt` and `dir/removed.txt` and adds `added.txt` and `new/added.txt`, describes where
/// the record holds no local change.
const CHANGED: &[&str] = &[
    "added.txt",
    "changed.txt",
    "dir/removed.txt",
    "new",
    "new/added.txt",
    "removed.txt",
];

/// The revision an operation's mount serves when the hold begins.
#[derive(Clone, Copy)]
enum Serving {
    /// None, as a new instance's mount.
    Nothing,
    /// The first revision.
    Before,
    /// The revision the hold is handed.
    Target,
}

struct Fixture {
    operation: SwfsOperation,
    repository: Arc<RepositoryContext>,
    target: Arc<State>,
    _instance: TestRepository,
    _mount: TempDir,
}

impl Fixture {
    async fn serving(serving: Serving) -> Self {
        Self::serving_with(serving, &[]).await
    }

    /// An operation begun on a mount serving what `serving` says, with the second revision to
    /// hand it, and with each of `users` a file SWFS froze holding that content, as it freezes
    /// each file the user changed.
    async fn serving_with(serving: Serving, users: &[(&str, &[u8])]) -> Self {
        let (immutable_store, mutable_store, _execution) =
            test_store_create().await.expect("test stores");
        let instance = test_repository_create(
            immutable_store,
            mutable_store,
            RepositoryId::from(uuid::Uuid::now_v7()),
        )
        .await;
        let write = |path: &str, content: &[u8]| {
            let full = instance.path.join(path);
            std::fs::create_dir_all(full.parent().expect("a parent")).expect("its directory");
            test_file_write(&full, content);
        };
        for (path, content) in BEFORE {
            write(path, content);
        }
        let first = test_commit_tree(&instance, "first").await;
        write("changed.txt", b"new");
        write("added.txt", b"added");
        write("new/added.txt", b"added below");
        for removed in ["removed.txt", "dir/removed.txt"] {
            std::fs::remove_file(instance.path.join(removed)).expect("removing a fixture file");
        }
        let target = test_commit_tree(&instance, "second").await;
        let repository = instance.repository.clone();
        // The instance stores the revision its mount serves until a command moves it.
        if let Serving::Before = serving {
            store_current_anchor(&repository, first.revision())
                .await
                .expect("storing the current anchor");
        }
        let served = match serving {
            Serving::Nothing => None,
            Serving::Before => Some(first.revision()),
            Serving::Target => Some(target.revision()),
        };
        let served = match served {
            Some(revision) => Some(
                State::deserialize(repository.clone(), revision)
                    .await
                    .expect("the served revision"),
            ),
            None => None,
        };

        let mount = TempDir::new("swfs-hold");
        let mount_root = mount.path().join("mount");
        std::fs::create_dir_all(&mount_root).expect("making the mount directory");
        let mount_path = MountPath::new(&mount_root).expect("a mount path");
        let resources = MountResources::for_test(repository.clone(), served, mount_path).await;
        resources.modified().set_trusted(true);
        let mut frozen = FakeFrozen::default();
        for (path, content) in users {
            let on_mount = mount_root.join(path);
            std::fs::create_dir_all(on_mount.parent().expect("a parent"))
                .expect("making its directory");
            std::fs::write(on_mount, content).expect("holding the user's file on the mount");
            frozen = frozen.with_file(&format!(r"\{}", path.replace('/', r"\")), content);
        }
        let snapshot = FrozenSnapshot::capture(Arc::new(frozen)).expect("the frozen files");
        let operation = SwfsOperation::for_test_frozen(
            SwfsInterface::unmounted(resources),
            &mount_root,
            snapshot,
        );
        Self {
            operation,
            repository,
            target,
            _instance: instance,
            _mount: mount,
        }
    }

    /// The files the mount's directory holds, by path from it.
    fn mounted(&self) -> Vec<String> {
        let root = self._mount.path().join("mount");
        let mut found = Vec::new();
        let mut pending = vec![root.clone()];
        while let Some(directory) = pending.pop() {
            for entry in std::fs::read_dir(&directory).expect("listing the mount") {
                let path = entry.expect("an entry").path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    let relative = path.strip_prefix(&root).expect("below the mount");
                    found.push(relative.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        found.sort();
        found
    }

    async fn hold(&self, options: HoldOptions) -> Result<(), FsError> {
        self.operation
            .hold_state(self.repository.clone(), self.target.clone(), options)
            .await
    }
}

/// Runs `test` in an execution context, as a command runs.
async fn in_context<F: Future>(test: F) -> F::Output {
    let (_, _, execution) = test_store_create().await.expect("test stores");
    LORE_CONTEXT.scope(execution, test).await
}

#[tokio::test]
async fn a_mount_serving_no_revision_names_its_root_alone() {
    in_context(async {
        let fixture = Fixture::serving(Serving::Nothing).await;

        fixture
            .hold(HoldOptions::default())
            .await
            .expect("the hold");

        assert!(fixture.operation.relists_root_for_test());
        assert!(fixture.operation.described_for_test().is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_dry_run_on_a_mount_serving_no_revision_names_nothing() {
    in_context(async {
        let fixture = Fixture::serving(Serving::Nothing).await;

        fixture
            .hold(HoldOptions {
                dry_run: true,
                ..Default::default()
            })
            .await
            .expect("the hold");

        assert!(!fixture.operation.relists_root_for_test());
    })
    .await;
}

#[tokio::test]
async fn a_hold_describes_the_paths_the_target_changes() {
    in_context(async {
        let fixture = Fixture::serving(Serving::Before).await;

        fixture
            .hold(HoldOptions::default())
            .await
            .expect("the hold");

        assert_eq!(fixture.operation.described_for_test(), CHANGED);
        assert!(!fixture.operation.relists_root_for_test());
    })
    .await;
}

#[tokio::test]
async fn a_hold_to_the_revision_served_describes_nothing() {
    in_context(async {
        let fixture = Fixture::serving(Serving::Target).await;

        fixture
            .hold(HoldOptions::default())
            .await
            .expect("the hold");

        assert!(fixture.operation.described_for_test().is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_dry_run_describes_nothing() {
    in_context(async {
        let fixture = Fixture::serving(Serving::Before).await;

        fixture
            .hold(HoldOptions {
                dry_run: true,
                ..Default::default()
            })
            .await
            .expect("the hold");

        assert!(fixture.operation.described_for_test().is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_hold_refuses_to_replace_a_local_edit() {
    in_context(async {
        let fixture =
            Fixture::serving_with(Serving::Before, &[("changed.txt", b"mine".as_slice())]).await;
        fixture
            .operation
            .record_for_test()
            .record(written("changed.txt"))
            .await;

        let refused = fixture.hold(HoldOptions::default()).await;

        assert!(refused.is_err_and(|error| error.is_local_modifications()));
        assert!(fixture.operation.described_for_test().is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_hold_refuses_to_replace_a_file_the_user_added() {
    in_context(async {
        let fixture =
            Fixture::serving_with(Serving::Before, &[("added.txt", b"mine".as_slice())]).await;
        fixture
            .operation
            .record_for_test()
            .record(created("added.txt", false))
            .await;

        let refused = fixture.hold(HoldOptions::default()).await;

        assert!(refused.is_err_and(|error| error.is_local_modifications()));
    })
    .await;
}

#[tokio::test]
async fn a_hold_refuses_to_replace_a_file_the_record_does_not_hold() {
    in_context(async {
        // SWFS froze it, and the record leaves it out, as it leaves out an ignored file.
        let fixture =
            Fixture::serving_with(Serving::Before, &[("added.txt", b"mine".as_slice())]).await;

        let refused = fixture.hold(HoldOptions::default()).await;

        assert!(refused.is_err_and(|error| error.is_local_modifications()));
        assert!(fixture.operation.described_for_test().is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_hold_refuses_to_place_a_directory_over_a_file_the_record_does_not_hold() {
    in_context(async {
        let fixture = Fixture::serving_with(Serving::Before, &[("new", b"mine".as_slice())]).await;

        let refused = fixture.hold(HoldOptions::default()).await;

        assert!(refused.is_err_and(|error| error.is_local_modifications()));
        assert!(fixture.operation.described_for_test().is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_hold_keeping_local_changes_leaves_a_file_the_record_does_not_hold() {
    in_context(async {
        let fixture =
            Fixture::serving_with(Serving::Before, &[("added.txt", b"mine".as_slice())]).await;

        fixture
            .hold(HoldOptions {
                keep_local: true,
                ..Default::default()
            })
            .await
            .expect("the hold");

        let kept: Vec<&str> = CHANGED
            .iter()
            .copied()
            .filter(|path| *path != "added.txt")
            .collect();
        assert_eq!(fixture.operation.described_for_test(), kept);
    })
    .await;
}

#[tokio::test]
async fn a_local_edit_holding_what_the_target_brings_refuses_nothing() {
    in_context(async {
        let fixture =
            Fixture::serving_with(Serving::Before, &[("changed.txt", b"new".as_slice())]).await;
        fixture
            .operation
            .record_for_test()
            .record(written("changed.txt"))
            .await;

        fixture
            .hold(HoldOptions::default())
            .await
            .expect("the hold");

        assert_eq!(fixture.operation.described_for_test(), CHANGED);
    })
    .await;
}

#[tokio::test]
async fn a_local_change_the_target_leaves_alone_refuses_nothing() {
    in_context(async {
        let fixture =
            Fixture::serving_with(Serving::Before, &[("dir/kept.txt", b"mine".as_slice())]).await;
        fixture
            .operation
            .record_for_test()
            .record(written("dir/kept.txt"))
            .await;

        fixture
            .hold(HoldOptions::default())
            .await
            .expect("the hold");

        assert_eq!(fixture.operation.described_for_test(), CHANGED);
    })
    .await;
}

#[tokio::test]
async fn a_local_deletion_refuses_nothing() {
    in_context(async {
        let fixture = Fixture::serving(Serving::Before).await;
        fixture
            .operation
            .record_for_test()
            .record(deleted("changed.txt", false))
            .await;

        fixture
            .hold(HoldOptions::default())
            .await
            .expect("the hold");
    })
    .await;
}

#[tokio::test]
async fn a_hold_keeping_local_changes_leaves_their_paths_to_the_user() {
    in_context(async {
        let fixture =
            Fixture::serving_with(Serving::Before, &[("changed.txt", b"mine".as_slice())]).await;
        let record = fixture.operation.record_for_test();
        record.record(written("changed.txt")).await;
        record.record(deleted("removed.txt", false)).await;

        fixture
            .hold(HoldOptions {
                keep_local: true,
                ..Default::default()
            })
            .await
            .expect("the hold");

        let kept: Vec<&str> = CHANGED
            .iter()
            .copied()
            .filter(|path| !["changed.txt", "removed.txt"].contains(path))
            .collect();
        assert_eq!(fixture.operation.described_for_test(), kept);
    })
    .await;
}

#[tokio::test]
async fn a_forced_hold_describes_a_path_holding_a_local_edit() {
    in_context(async {
        let fixture =
            Fixture::serving_with(Serving::Before, &[("changed.txt", b"mine".as_slice())]).await;
        fixture
            .operation
            .record_for_test()
            .record(written("changed.txt"))
            .await;

        fixture
            .hold(HoldOptions {
                overwrite_local: true,
                ..Default::default()
            })
            .await
            .expect("the hold");

        assert_eq!(fixture.operation.described_for_test(), CHANGED);
    })
    .await;
}

#[tokio::test]
async fn a_hold_resetting_local_changes_describes_an_edit_the_target_leaves_alone() {
    in_context(async {
        let fixture =
            Fixture::serving_with(Serving::Before, &[("dir/kept.txt", b"mine".as_slice())]).await;
        fixture
            .operation
            .record_for_test()
            .record(written("dir/kept.txt"))
            .await;

        fixture
            .hold(HoldOptions {
                reset_local: true,
                ..Default::default()
            })
            .await
            .expect("the hold");

        let mut reset: Vec<&str> = CHANGED.to_vec();
        reset.push("dir/kept.txt");
        reset.sort_unstable();
        assert_eq!(fixture.operation.described_for_test(), reset);
    })
    .await;
}

#[tokio::test]
async fn an_operation_holds_the_revisions_of_its_own_repository_alone() {
    in_context(async {
        let fixture = Fixture::serving(Serving::Before).await;
        let other = Fixture::serving(Serving::Before).await;

        assert!(fixture.operation.holds_revisions_of(&fixture.repository));
        assert!(!fixture.operation.holds_revisions_of(&other.repository));
    })
    .await;
}

#[tokio::test]
async fn an_instance_left_at_its_revision_after_a_hold_describes_and_writes_nothing() {
    in_context(async {
        // The instance still stores the first revision, as where a sync fails after the hold.
        let fixture = Fixture::serving(Serving::Before).await;
        fixture
            .hold(HoldOptions::default())
            .await
            .expect("the hold");

        fixture
            .operation
            .realize_for_test()
            .await
            .expect("realizing");

        assert!(fixture.operation.described_for_test().is_empty());
        assert!(fixture.mounted().is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_failed_operation_after_a_hold_writes_nothing_through_the_mount() {
    in_context(async {
        let fixture = Fixture::serving(Serving::Before).await;
        fixture
            .hold(HoldOptions::default())
            .await
            .expect("the hold");

        // Fails at the thaw, which a mount that was never frozen cannot take, after realizing.
        let _ = fixture.operation.finalize(true, false).await;

        assert!(fixture.mounted().is_empty());
    })
    .await;
}

#[tokio::test]
async fn an_instance_moved_to_the_target_describes_what_the_hold_noted() {
    in_context(async {
        let fixture = Fixture::serving(Serving::Before).await;
        fixture
            .hold(HoldOptions::default())
            .await
            .expect("the hold");
        store_current_anchor(&fixture.repository, fixture.target.revision())
            .await
            .expect("storing the target as current");

        fixture
            .operation
            .realize_for_test()
            .await
            .expect("realizing");

        assert_eq!(fixture.operation.described_for_test(), CHANGED);
        assert!(fixture.mounted().is_empty());
    })
    .await;
}
