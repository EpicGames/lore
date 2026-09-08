// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)] // Test fixture writes; not subject to repository write-token discipline.

    use std::fs;
    use std::io::Write;

    use lore_base::runtime::LORE_CONTEXT;
    use lore_base::runtime::runtime;
    use lore_base::types::Context;
    use lore_revision::branch;
    use lore_revision::commit;
    use lore_revision::commit::CommitOptions;
    use lore_revision::file;
    use lore_revision::interface::LoreArray;
    use lore_revision::interface::LoreString;
    use lore_revision::lore::RepositoryId;
    use lore_revision::node::NodeFlags;
    use lore_revision::node::ROOT_NODE;
    use lore_revision::repository;
    use lore_revision::revision::sync;
    use lore_revision::revision::sync::SyncOptions;
    use lore_revision::stage;
    use lore_revision::stage::StageOptions;

    include!("helper.rs");

    /// The file the executable bit test carries across two revisions.
    const SCRIPT: &str = "script.sh";
    const FIRST: &[u8] = b"#!/bin/sh\necho first";
    const SECOND: &[u8] = b"#!/bin/sh\necho second";

    /// Syncs `instance` to `revision`, discarding local modifications where `reset` asks it to.
    async fn sync_to(instance: &TestRepository, revision: lore_base::types::Hash, reset: bool) {
        sync::sync_boxed(
            instance.repository.clone(),
            &instance.write_token,
            SyncOptions {
                revision: Some(revision.to_string()),
                reset,
                ..Default::default()
            },
        )
        .await
        .expect("Failed to sync to the revision");
    }

    /// A repository whose second revision rewrites [`SCRIPT`], answered beside the working tree
    /// standing on the first revision with the file marked executable by hand.
    #[cfg(target_family = "unix")]
    async fn a_chmodded_working_tree(
        immutable_store: std::sync::Arc<dyn lore_storage::ImmutableStore>,
        mutable_store: std::sync::Arc<dyn lore_storage::MutableStore>,
    ) -> (TestRepository, lore_base::types::Hash) {
        use std::os::unix::fs::PermissionsExt;

        let instance = test_repository_create(
            immutable_store,
            mutable_store,
            RepositoryId::from(uuid::Uuid::now_v7()),
        )
        .await;
        let script = instance.path.join(SCRIPT);

        test_file_write(script.as_path(), FIRST);
        let first = test_commit_tree(&instance, "First").await.revision();
        test_file_write(script.as_path(), SECOND);
        let second = test_commit_tree(&instance, "Second").await.revision();

        sync_to(&instance, first, false).await;
        std::fs::set_permissions(script.as_path(), std::fs::Permissions::from_mode(0o755))
            .expect("Failed to set the executable bit");

        (instance, second)
    }

    /// Whether the working file at `path` carries the executable bit.
    #[cfg(target_family = "unix")]
    fn working_executable(path: &std::path::Path) -> bool {
        use std::os::unix::fs::PermissionsExt;

        fs::metadata(path)
            .expect("The working file must be readable")
            .permissions()
            .mode()
            & 0o111
            != 0
    }

    /// A chmod is a modification of the executable bit and nothing else, which the content an
    /// incoming revision carries answers nothing about. A sync to that revision writes the content
    /// and leaves the bit, so the change the user made stands as a local modification against the
    /// revision the tree lands on rather than being reverted by the write.
    #[cfg(target_family = "unix")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_sync_writes_new_content_and_keeps_a_local_executable_bit() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let (instance, second) =
                    a_chmodded_working_tree(immutable_store, mutable_store).await;
                let script = instance.path.join(SCRIPT);

                sync_to(&instance, second, false).await;

                assert_eq!(
                    fs::read(script.as_path()).expect("The synced file must be readable"),
                    SECOND,
                    "the sync has to carry the content the revision it lands on holds"
                );
                assert!(
                    working_executable(script.as_path()),
                    "the bit the user set has to survive the write"
                );

                let (current, staged) = test_anchor_states(&instance.repository).await;
                let scanned =
                    test_reported(&test_scan(instance.repository.clone(), staged, current).await);
                assert!(
                    scanned.contains(&("M".to_string(), SCRIPT.to_string())),
                    "the bit has to stand as a local modification against the revision synced \
                     to, reported {scanned:?}"
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// A reset discards local modifications, which the executable bit is one of: the file is left
    /// holding the mode its revision names.
    #[cfg(target_family = "unix")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reset_sync_discards_a_local_executable_bit() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let (instance, second) =
                    a_chmodded_working_tree(immutable_store, mutable_store).await;
                let script = instance.path.join(SCRIPT);

                sync_to(&instance, second, true).await;

                assert_eq!(
                    fs::read(script.as_path()).expect("The synced file must be readable"),
                    SECOND,
                    "a reset carries the content the revision it lands on holds"
                );
                assert!(
                    !working_executable(script.as_path()),
                    "a reset leaves the mode the revision names, the local bit with it"
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// A path that is a file in one revision and a directory in the next. A reset sync back to the
    /// file diffs the target against the working tree, where the directory and everything under
    /// it has to be reported so it is deleted before the file is written in its place; reporting
    /// only the directory left it in the way and the write failed with "Is a directory".
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reset_sync_turns_a_directory_back_into_a_file() {
        const ENTRY: &str = "entry";
        const CONTENT: &[u8] = b"entry as a file";

        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let instance = Box::pin(test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                ))
                .await;
                let entry = instance.path.join(ENTRY);

                test_file_write(entry.as_path(), CONTENT);
                let as_file = test_commit_tree(&instance, "Entry is a file")
                    .await
                    .revision();

                fs::remove_file(entry.as_path()).expect("Failed to remove the file");
                fs::create_dir_all(entry.join("sub")).expect("Failed to create the directory");
                test_file_write(entry.join("inner").as_path(), b"inner");
                test_file_write(entry.join("sub").join("deep").as_path(), b"deep");
                let as_directory = test_commit_tree(&instance, "Entry is a directory")
                    .await
                    .revision();

                sync_to(&instance, as_file, true).await;
                assert_eq!(
                    fs::read(entry.as_path()).expect("The entry must be a readable file"),
                    CONTENT,
                    "a reset sync has to replace the directory with the file the revision holds"
                );

                sync_to(&instance, as_directory, true).await;
                assert_eq!(
                    fs::read(entry.join("sub").join("deep").as_path())
                        .expect("The nested file must be readable"),
                    b"deep",
                    "a reset sync forward has to bring the directory and its content back"
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// The directory that replaced the file is the root of a nested repository: the walk never
    /// descends into one, so a reset sync reports nothing under it, the non-recursive directory
    /// delete keeps it, and the sync fails without touching the nested repository's working files.
    ///
    /// The clock is paused, so the waits between the sync's attempts to remove the directory pass
    /// at once.
    #[tokio::test(start_paused = true)]
    async fn a_reset_sync_leaves_a_nested_repository_that_replaced_a_file_alone() {
        const ENTRY: &str = "entry";

        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let instance = Box::pin(test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                ))
                .await;
                let entry = instance.path.join(ENTRY);

                test_file_write(entry.as_path(), b"entry as a file");
                let as_file = test_commit_tree(&instance, "Entry is a file")
                    .await
                    .revision();

                fs::remove_file(entry.as_path()).expect("Failed to remove the file");
                fs::create_dir_all(entry.join(".lore"))
                    .expect("Failed to mark a nested repository");
                test_file_write(entry.join("work").as_path(), b"another repository's work");

                let result = sync::sync_boxed(
                    instance.repository.clone(),
                    &instance.write_token,
                    SyncOptions {
                        revision: Some(as_file.to_string()),
                        reset: true,
                        ..Default::default()
                    },
                )
                .await;
                assert!(
                    result.is_err(),
                    "a nested repository in the way has to fail the sync rather than be emptied"
                );
                assert_eq!(
                    fs::read(entry.join("work").as_path())
                        .expect("The nested repository's file must still be there"),
                    b"another repository's work",
                    "a reset sync must not delete another repository's working files"
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// A reset sync to another revision carries its change to a committed file an ignore rule
    /// matches over a local edit, and its deletes of others, one with its directory, as a sync
    /// does. It restores one deleted locally and one a directory of build output replaced, and
    /// leaves untracked files alone whether a rule matches them or not, one in the deleted
    /// directory.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reset_sync_carries_a_revision_over_ignored_committed_files() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let instance = Box::pin(test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                ))
                .await;
                let path = |relative: &str| instance.path.join(relative);

                fs::create_dir_all(path("saved/old")).expect("Failed to create the directories");
                for relative in [
                    "cache.tmp",
                    "gone.tmp",
                    "swap.tmp",
                    "saved/config.ini",
                    "saved/old/a.ini",
                ] {
                    test_file_write(&path(relative), b"committed");
                }
                let first = test_commit_tree(&instance, "Committed").await.revision();
                test_file_write(&path("cache.tmp"), b"incoming");
                fs::remove_file(path("gone.tmp")).expect("Failed to delete the file");
                fs::remove_dir_all(path("saved/old")).expect("Failed to delete the directory");
                let second = test_commit_tree(&instance, "Changed and deleted")
                    .await
                    .revision();

                sync_to(&instance, first, false).await;
                test_file_write(&path("cache.tmp"), b"local");
                fs::remove_file(path("saved/config.ini")).expect("Failed to delete the file");
                fs::remove_file(path("swap.tmp")).expect("Failed to delete the file");
                fs::create_dir_all(path("swap.tmp")).expect("Failed to create the directory");
                test_file_write(&path("swap.tmp/out.bin"), b"output");
                for relative in ["build.tmp", "notes.txt", "saved/old/run.log"] {
                    test_file_write(&path(relative), b"untracked");
                }

                let ignoring = test_filter_context(
                    &instance,
                    instance.repository.immutable_store(),
                    instance.repository.mutable_store.clone(),
                    &["*.tmp", "saved/"],
                    &[],
                );
                sync::sync_boxed(
                    ignoring,
                    &instance.write_token,
                    SyncOptions {
                        revision: Some(second.to_string()),
                        reset: true,
                        ..Default::default()
                    },
                )
                .await
                .expect("Failed to reset the working tree");

                for (relative, expected) in [
                    ("cache.tmp", Some(&b"incoming"[..])),
                    ("saved/config.ini", Some(&b"committed"[..])),
                    ("swap.tmp", Some(&b"committed"[..])),
                    ("build.tmp", Some(&b"untracked"[..])),
                    ("notes.txt", Some(&b"untracked"[..])),
                    ("saved/old/run.log", Some(&b"untracked"[..])),
                    ("gone.tmp", None),
                    ("saved/old/a.ini", None),
                ] {
                    assert_eq!(
                        fs::read(path(relative)).ok().as_deref(),
                        expected,
                        "{relative} after the reset"
                    );
                }
            }))
            .await
            .expect("Test task failed");
    }

    /// A reset sync counts an entry tracked only where the current revision holds one of the
    /// same name and kind, so it leaves alone untracked entries that took the place of a committed
    /// one: a file where a directory was, a directory where a file was, and a file named as the
    /// directory it sits in, which stands where the current revision holds a file of that name and
    /// the incoming one a directory.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reset_sync_counts_an_entry_tracked_only_as_the_kind_the_revision_holds() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let instance = Box::pin(test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                ))
                .await;
                let path = |relative: &str| instance.path.join(relative);

                fs::create_dir_all(path("cache")).expect("Failed to create the directory");
                for relative in ["cache/a.bin", "old", "dir"] {
                    test_file_write(&path(relative), b"committed");
                }
                let first = test_commit_tree(&instance, "Committed").await.revision();
                fs::remove_dir_all(path("cache")).expect("Failed to delete the directory");
                fs::remove_file(path("old")).expect("Failed to delete the file");
                fs::remove_file(path("dir")).expect("Failed to delete the file");
                fs::create_dir_all(path("dir")).expect("Failed to create the directory");
                test_file_write(&path("dir/keep.ini"), b"incoming");
                let second = test_commit_tree(&instance, "Deleted and replaced")
                    .await
                    .revision();

                sync_to(&instance, first, false).await;
                fs::remove_dir_all(path("cache")).expect("Failed to delete the directory");
                test_file_write(&path("cache"), b"untracked");
                fs::remove_file(path("old")).expect("Failed to delete the file");
                fs::create_dir_all(path("old")).expect("Failed to create the directory");
                test_file_write(&path("old/old"), b"untracked");
                fs::remove_file(path("dir")).expect("Failed to delete the file");
                fs::create_dir_all(path("dir")).expect("Failed to create the directory");
                test_file_write(&path("dir/dir"), b"untracked");

                sync_to(&instance, second, true).await;

                for (relative, expected) in [
                    ("cache", &b"untracked"[..]),
                    ("old/old", b"untracked"),
                    ("dir/dir", b"untracked"),
                    ("dir/keep.ini", b"incoming"),
                ] {
                    assert_eq!(
                        fs::read(path(relative)).ok().as_deref(),
                        Some(expected),
                        "{relative} after the reset"
                    );
                }
            }))
            .await
            .expect("Test task failed");
    }

    /// A reset sync to a revision that lacks a committed file deletes the entry spelled as the
    /// current revision holds it and leaves an untracked one spelled in another case beside it.
    /// Where the working tree holds the file in one other case only, that entry stands for it, and
    /// where it holds the file in several other cases, none does and all stay.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reset_sync_deletes_only_the_spelling_the_current_revision_tracks() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let instance = Box::pin(test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                ))
                .await;
                let path = |relative: &str| instance.path.join(relative);

                test_file_write(&path("keep.txt"), b"committed");
                let first = test_commit_tree(&instance, "First").await.revision();
                for relative in ["Foo", "Bar", "Baz"] {
                    test_file_write(&path(relative), b"committed");
                }
                test_commit_tree(&instance, "Second").await;
                test_file_write(&path("foo"), b"untracked");
                fs::rename(path("Bar"), path("bar")).expect("Failed to rename the file");
                fs::rename(path("Baz"), path("baz")).expect("Failed to rename the file");
                test_file_write(&path("BAZ"), b"untracked");

                sync_to(&instance, first, true).await;

                for (relative, expected) in [
                    ("keep.txt", Some(&b"committed"[..])),
                    ("foo", Some(&b"untracked"[..])),
                    ("Foo", None),
                    ("bar", None),
                    ("baz", Some(&b"committed"[..])),
                    ("BAZ", Some(&b"untracked"[..])),
                ] {
                    assert_eq!(
                        fs::read(path(relative)).ok().as_deref(),
                        expected,
                        "{relative} after the reset"
                    );
                }
            }))
            .await
            .expect("Test task failed");
    }

    /// A reset sync over a tracked directory the working tree holds under its own spelling and
    /// another restores the tracked file under the tree's spelling and leaves the other spelling,
    /// an untracked directory, as it is: a file there of the tracked file's name, holding content
    /// of the user's, and an untracked file stay. Only a case-sensitive file system holds the two
    /// spellings side by side.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reset_sync_leaves_another_spelling_of_a_tracked_directory_untracked() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let instance = Box::pin(test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                ))
                .await;
                if case_insensitive(&instance.path) {
                    return;
                }
                let path = |relative: &str| instance.path.join(relative);
                fs::create_dir_all(path("Docs")).expect("Failed to create the directory");
                test_file_write(&path("Docs/a.txt"), b"committed");
                let first = test_commit_tree(&instance, "First").await.revision();
                test_file_write(&path("Docs/a.txt"), b"changed");
                fs::create_dir_all(path("docs")).expect("Failed to create the directory");
                test_file_write(&path("docs/a.txt"), b"user");
                test_file_write(&path("docs/u.txt"), b"untracked");

                sync_to(&instance, first, true).await;

                let expected = std::collections::BTreeMap::from([
                    ("Docs".to_string(), None),
                    ("Docs/a.txt".to_string(), Some(b"committed".to_vec())),
                    ("docs".to_string(), None),
                    ("docs/a.txt".to_string(), Some(b"user".to_vec())),
                    ("docs/u.txt".to_string(), Some(b"untracked".to_vec())),
                ]);
                assert_eq!(working_tree(instance.path.as_path()), expected);
            }))
            .await
            .expect("Test task failed");
    }

    /// A provider that holds its state in a `State` refuses a sync restricted to a dependency set,
    /// as it holds whole revisions, before the instance moves.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_provider_holding_its_state_refuses_a_dependency_set() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let instance = test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                )
                .await;
                let script = instance.path.join(SCRIPT);
                test_file_write(script.as_path(), FIRST);
                let first = test_commit_tree(&instance, "First").await.revision();
                test_file_write(script.as_path(), SECOND);
                let second = test_commit_tree(&instance, "Second").await.revision();

                let (holding, _) = test_holding_context(&instance.repository);
                let result = sync::sync_boxed(
                    holding,
                    &instance.write_token,
                    SyncOptions {
                        revision: Some(first.to_string()),
                        root_files: vec![SCRIPT.to_string()],
                        ..Default::default()
                    },
                )
                .await;

                assert!(
                    matches!(result, Err(sync::SyncError::InvalidArguments(_))),
                    "the sync is refused, got {result:?}"
                );
                let (current, _) =
                    lore_revision::instance::load_current_anchor_boxed(&instance.repository)
                        .await
                        .expect("Failed to load current anchor");
                assert_eq!(
                    current, second,
                    "the instance stays at the revision it stood on"
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// The directory the case tests delete, and the file in it a revision renames in case alone.
    const PLUGIN: &str = "Plugin";
    const BUILD_RULES: &str = "VerseInput.Build.cs";
    const BUILD_RULES_RENAMED: &str = "VerseInput.build.cs";

    /// Commits `instance` holding [`BUILD_RULES`] in [`PLUGIN`] and then a revision renaming it to
    /// [`BUILD_RULES_RENAMED`], answering both.
    async fn commit_a_rename_in_case_alone(
        instance: &TestRepository,
    ) -> (lore_base::types::Hash, lore_base::types::Hash) {
        let directory = instance.path.join(PLUGIN);
        fs::create_dir_all(directory.as_path()).expect("Failed to create the directory");
        test_file_write(directory.join(BUILD_RULES).as_path(), b"build rules");
        let first = test_commit_tree(instance, "First").await.revision();

        fs::rename(
            directory.join(BUILD_RULES),
            directory.join(BUILD_RULES_RENAMED),
        )
        .expect("Failed to rename the file");
        file::stage::stage(
            instance.repository.clone(),
            &instance.write_token,
            LoreArray::from_vec(vec![LoreString::from(&instance.path)]),
            StageOptions {
                scan: true,
                case_change: stage::StageCaseChange::Rename,
                ..Default::default()
            },
        )
        .await
        .expect("Failed to stage the rename");
        let second = test_commit(instance, "Second").await.revision();
        (first, second)
    }

    /// A repository keeping its own stores, which hold the branch metadata a new branch reads, on
    /// an instance of its own.
    async fn local_repository() -> TestRepository {
        let tempdir = generate_tempdir();
        let path = tempdir.to_path_buf();
        fs::create_dir_all(path.as_path()).expect("Create directory failed");
        let write_token = repository::RepositoryWriteToken::acquire(path.as_path()).await;
        let repository = repository::create_local(
            path.as_path(),
            &write_token,
            RepositoryId::from(uuid::Uuid::now_v7()),
            Context::from(uuid::Uuid::now_v7()),
            branch::DEFAULT_DEFAULT_NAME.to_string(),
            repository::RepositoryConfig::default(),
            false,
        )
        .await
        .expect("Failed to create repository");
        TestRepository {
            repository,
            write_token,
            path,
            _tempdir: tempdir,
        }
    }

    /// A file the working tree spells in another case than the revision does goes with the
    /// directory a merged branch deletes. The repository keeps its own stores, which hold the
    /// branch metadata a new branch reads.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_merge_deletes_a_directory_holding_a_case_variant_of_its_file() {
        let _ = test_store_create().await.expect("Failed to create stores");
        let offline =
            test_execution_with(lore_revision::interface::LoreGlobalArgs::default().set_offline());

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(offline, async move {
                let instance = Box::pin(local_repository()).await;
                let (first, second) = Box::pin(commit_a_rename_in_case_alone(&instance)).await;
                let directory = instance.path.join(PLUGIN);

                branch::create::create(
                    instance.repository.clone(),
                    &instance.write_token,
                    "feature".to_string(),
                    None,
                    String::new(),
                    None,
                    false,
                )
                .await
                .expect("Failed to create the branch");
                let (_, feature) =
                    lore_revision::instance::load_current_anchor_boxed(&instance.repository)
                        .await
                        .expect("Failed to load the current anchor");
                fs::remove_dir_all(directory.as_path()).expect("Failed to remove the directory");
                test_commit_tree(&instance, "Delete the directory").await;

                sync_to(&instance, first, false).await;
                sync_to(&instance, second, false).await;
                fs::rename(
                    directory.join(BUILD_RULES_RENAMED),
                    directory.join(BUILD_RULES),
                )
                .expect("Failed to spell the file in another case");
                let unrelated = instance.path.join("unrelated.txt");
                test_file_write(unrelated.as_path(), b"main moves on");
                file::stage::stage(
                    instance.repository.clone(),
                    &instance.write_token,
                    LoreArray::from_vec(vec![LoreString::from(&unrelated)]),
                    StageOptions::default(),
                )
                .await
                .expect("Failed to stage the unrelated file");
                test_commit(&instance, "Main moves on").await;

                Box::pin(branch::merge::merge_start(
                    instance.repository.clone(),
                    &instance.write_token,
                    feature,
                    branch::merge::MergeStartOptions {
                        message: "merge feature into main".to_string(),
                        link_messages: std::collections::HashMap::new(),
                        no_commit: true,
                        scope: branch::merge::MergeScope::MainOnly,
                        inherit_metadata: lore_revision::metadata::MetadataInherit::default(),
                        metadata: Default::default(),
                    },
                ))
                .await
                .expect("The merge has to take the directory");

                assert!(
                    !directory.exists(),
                    "the merge has to delete the directory with the file it holds"
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// The file a revision moves out of [`PLUGIN`] as it deletes the directory, the spelling the
    /// working tree holds it under, and the directory it moves to.
    #[cfg(target_os = "linux")]
    const RULES: &str = "Rules.cs";
    #[cfg(target_os = "linux")]
    const RULES_VARIANT: &str = "rules.cs";
    #[cfg(target_os = "linux")]
    const SHARED: &str = "Shared";

    /// Commits `instance` holding `content` as [`RULES`] in [`PLUGIN`] and then a revision moving
    /// it into [`SHARED`] as `carried` and deleting [`PLUGIN`], answering the second. The working
    /// tree is left on the first revision, holding `variant` as [`RULES_VARIANT`] in place of the
    /// file.
    #[cfg(target_os = "linux")]
    async fn a_move_out_of_a_deleted_directory(
        instance: &TestRepository,
        content: &[u8],
        carried: &[u8],
        variant: &[u8],
    ) -> lore_base::types::Hash {
        let directory = instance.path.join(PLUGIN);
        let shared = instance.path.join(SHARED);
        fs::create_dir_all(directory.as_path()).expect("Failed to create the directory");
        test_file_write(directory.join(RULES).as_path(), content);
        let first = test_commit_tree(instance, "First").await.revision();

        fs::create_dir_all(shared.as_path()).expect("Failed to create the destination");
        fs::rename(directory.join(RULES), shared.join(RULES)).expect("Failed to move the file");
        test_file_write(shared.join(RULES).as_path(), carried);
        file::stage::stage_move(
            instance.repository.clone(),
            &instance.write_token,
            directory.join(RULES).to_string_lossy().into_owned(),
            shared.join(RULES).to_string_lossy().into_owned(),
            StageOptions {
                scan: true,
                ..Default::default()
            },
        )
        .await
        .expect("Failed to stage the move");
        fs::remove_dir(directory.as_path()).expect("Failed to remove the directory");
        file::stage::stage(
            instance.repository.clone(),
            &instance.write_token,
            LoreArray::from_vec(vec![LoreString::from(&directory)]),
            StageOptions {
                scan: true,
                ..Default::default()
            },
        )
        .await
        .expect("Failed to stage the directory delete");
        let second = test_commit(instance, "Second").await.revision();

        sync_to(instance, first, false).await;
        fs::remove_file(directory.join(RULES)).expect("Failed to remove the file");
        test_file_write(directory.join(RULES_VARIANT).as_path(), variant);
        second
    }

    /// A case variant of a file a revision moves out of a directory it deletes goes with the
    /// directory once the move has written its destination, where it holds the content the move
    /// starts from or the content it carries.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_deleted_directory_takes_a_case_variant_of_a_file_moved_out_of_it() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let content: &[u8] = b"rules";
                let edited: &[u8] = b"rules, edited";
                for (carried, variant) in [(content, content), (edited, content), (edited, edited)]
                {
                    let instance = test_repository_create(
                        immutable_store.clone(),
                        mutable_store.clone(),
                        RepositoryId::from(uuid::Uuid::now_v7()),
                    )
                    .await;
                    let second = Box::pin(a_move_out_of_a_deleted_directory(
                        &instance, content, carried, variant,
                    ))
                    .await;

                    sync_to(&instance, second, false).await;

                    assert_eq!(
                        fs::read(instance.path.join(SHARED).join(RULES)).expect("The moved file"),
                        carried
                    );
                    assert!(
                        !instance.path.join(PLUGIN).exists(),
                        "A variant holding {} goes, the move carrying {}",
                        String::from_utf8_lossy(variant),
                        String::from_utf8_lossy(carried)
                    );
                }
            }))
            .await
            .expect("Test task failed");
    }

    /// Syncs a working tree holding `variant` as [`RULES_VARIANT`] in a directory nested in
    /// [`PLUGIN`], in place of the [`RULES`] the first revision holds there, to a second revision
    /// deleting [`PLUGIN`]. Answers whether the variant and [`PLUGIN`] remain, and how the sync
    /// ended.
    #[cfg(target_os = "linux")]
    async fn sync_over_a_nested_case_variant(
        instance: &TestRepository,
        variant: &[u8],
    ) -> (bool, bool, Result<(), sync::SyncError>) {
        let directory = instance.path.join(PLUGIN);
        let nested = directory.join("Sub");
        fs::create_dir_all(nested.as_path()).expect("Failed to create the directory");
        test_file_write(nested.join(RULES).as_path(), b"rules");
        let first = test_commit_tree(instance, "First").await.revision();

        fs::remove_dir_all(directory.as_path()).expect("Failed to remove the directory");
        file::stage::stage(
            instance.repository.clone(),
            &instance.write_token,
            LoreArray::from_vec(vec![LoreString::from(&directory)]),
            StageOptions {
                scan: true,
                ..Default::default()
            },
        )
        .await
        .expect("Failed to stage the directory delete");
        let second = test_commit(instance, "Second").await.revision();

        sync_to(instance, first, false).await;
        fs::remove_file(nested.join(RULES)).expect("Failed to remove the file");
        test_file_write(nested.join(RULES_VARIANT).as_path(), variant);

        let result = sync::sync_boxed(
            instance.repository.clone(),
            &instance.write_token,
            SyncOptions {
                revision: Some(second.to_string()),
                ..Default::default()
            },
        )
        .await;
        (
            nested.join(RULES_VARIANT).exists(),
            directory.exists(),
            result,
        )
    }

    /// A case variant of a file in a directory nested in one a revision deletes goes with the
    /// directories where it holds the file's content, and refuses the sync, keeping both, where it
    /// holds other content.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_deleted_directory_takes_a_nested_case_variant_holding_its_file() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                for (variant, goes) in [(&b"rules"[..], true), (&b"mine!"[..], false)] {
                    let instance = test_repository_create(
                        immutable_store.clone(),
                        mutable_store.clone(),
                        RepositoryId::from(uuid::Uuid::now_v7()),
                    )
                    .await;
                    let (variant_left, directory_left, result) =
                        Box::pin(sync_over_a_nested_case_variant(&instance, variant)).await;
                    let content = String::from_utf8_lossy(variant);
                    if goes {
                        result.expect("A variant holding the file's content is no local work");
                    } else {
                        assert!(
                            result.is_err_and(|err| err.is_local_modifications()),
                            "A variant holding {content} is local work"
                        );
                    }
                    assert_eq!(variant_left, !goes, "The variant holding {content}");
                    assert_eq!(directory_left, !goes, "The directory over the variant");
                }
            }))
            .await
            .expect("Test task failed");
    }

    /// A forced sync keeps a case variant of a file the revision moves out of a directory it
    /// deletes where the variant holds other content of the same size, and the directory with it.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_forced_sync_keeps_an_edited_case_variant_of_a_file_moved_out_of_a_deleted_directory()
    {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let instance = test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                )
                .await;
                let content = b"rules";
                let edited = b"mine!";
                let second = Box::pin(a_move_out_of_a_deleted_directory(
                    &instance, content, content, edited,
                ))
                .await;

                LORE_CONTEXT
                    .scope(forced_execution(), sync_to(&instance, second, false))
                    .await;

                assert_eq!(
                    fs::read(instance.path.join(SHARED).join(RULES)).expect("The moved file"),
                    content
                );
                assert_eq!(
                    fs::read(instance.path.join(PLUGIN).join(RULES_VARIANT))
                        .expect("The edited variant"),
                    edited
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// The content the second revision of [`a_rename_in_case_alone`] gives the file it renames.
    const GUIDE_2: &[u8] = b"guide-2";

    /// Stages the working tree of `instance`, taking a name changed in case alone for a rename,
    /// and commits it, answering the revision.
    async fn commit_case_renames(
        instance: &TestRepository,
        message: &str,
    ) -> lore_base::types::Hash {
        file::stage::stage(
            instance.repository.clone(),
            &instance.write_token,
            LoreArray::from_vec(vec![LoreString::from(&instance.path)]),
            StageOptions {
                scan: true,
                case_change: stage::StageCaseChange::Rename,
                ..Default::default()
            },
        )
        .await
        .expect("Failed to stage the rename");
        test_commit(instance, message).await.revision()
    }

    /// Commits `instance` holding `Docs/guide.txt`, and then a revision renaming it to
    /// `Docs/GUIDE.txt` holding [`GUIDE_2`], and syncs it back to the first, which leaves the
    /// working tree holding `Docs/guide.txt`. Answers the second revision.
    async fn a_rename_in_case_alone(instance: &TestRepository) -> lore_base::types::Hash {
        let docs = instance.path.join("Docs");
        fs::create_dir_all(docs.as_path()).expect("Failed to create the directory");
        test_file_write(docs.join("guide.txt").as_path(), b"guide");
        let first = test_commit_tree(instance, "First").await.revision();
        fs::rename(docs.join("guide.txt"), docs.join("GUIDE.txt"))
            .expect("Failed to rename the file");
        test_file_write(docs.join("GUIDE.txt").as_path(), GUIDE_2);
        let second = commit_case_renames(instance, "Second").await;
        sync_to(instance, first, false).await;
        second
    }

    /// Asserts that a scan of `instance` finds the working tree holding what its revision does.
    async fn assert_scan_is_clean(instance: &TestRepository) {
        let (current, staged) = test_anchor_states(&instance.repository).await;
        let scanned = test_reported(&test_scan(instance.repository.clone(), staged, current).await);
        assert!(scanned.is_empty(), "the sync left changes: {scanned:?}");
    }

    /// A sync of a move renames the file the working tree holds the source in under another case,
    /// where it holds the content the move starts from, rather than writing the destination beside
    /// it: the working tree is left holding the one file the revision does.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_sync_moves_the_file_a_working_tree_holds_spelled_in_another_case() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let instance = Box::pin(test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                ))
                .await;
                let second = Box::pin(a_rename_in_case_alone(&instance)).await;
                let docs = instance.path.join("Docs");
                fs::rename(docs.join("guide.txt"), docs.join("Guide.txt"))
                    .expect("Failed to spell the file in another case");

                sync_to(&instance, second, false).await;

                assert_eq!(
                    working_tree(docs.as_path()),
                    [("GUIDE.txt".to_string(), Some(GUIDE_2.to_vec()))].into()
                );
                assert_scan_is_clean(&instance).await;
            }))
            .await
            .expect("Test task failed");
    }

    /// A sync of a move leaves in place a file the working tree holds the source in under another
    /// case where it holds content of its own, even forced, and where it holds the source under two
    /// other spellings, neither of them stands for it. The move writes its destination beside them.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_sync_leaves_an_edited_or_ambiguous_spelling_of_a_moved_file_in_place() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                for (spellings, content) in [
                    (&["Guide.txt"][..], &b"mine!"[..]),
                    (&["Guide.txt", "gUIDE.txt"], b"guide"),
                ] {
                    let instance = Box::pin(test_repository_create(
                        immutable_store.clone(),
                        mutable_store.clone(),
                        RepositoryId::from(uuid::Uuid::now_v7()),
                    ))
                    .await;
                    let second = Box::pin(a_rename_in_case_alone(&instance)).await;
                    let docs = instance.path.join("Docs");
                    fs::remove_file(docs.join("guide.txt")).expect("Failed to remove the file");
                    for spelling in spellings {
                        test_file_write(docs.join(spelling).as_path(), content);
                    }

                    LORE_CONTEXT
                        .scope(forced_execution(), sync_to(&instance, second, false))
                        .await;

                    let mut expected: std::collections::BTreeMap<_, _> = spellings
                        .iter()
                        .map(|spelling| (spelling.to_string(), Some(content.to_vec())))
                        .collect();
                    expected.insert("GUIDE.txt".to_string(), Some(GUIDE_2.to_vec()));
                    assert_eq!(
                        working_tree(docs.as_path()),
                        expected,
                        "holding {spellings:?}"
                    );
                }
            }))
            .await
            .expect("Test task failed");
    }

    /// A sync of a directory's rename in case alone renames the directory the working tree holds
    /// in a third spelling, with what it holds, rather than writing the destination beside it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_sync_moves_the_directory_a_working_tree_holds_spelled_in_another_case() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let instance = Box::pin(test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                ))
                .await;
                let path = |relative: &str| instance.path.join(relative);
                fs::create_dir_all(path("Docs")).expect("Failed to create the directory");
                test_file_write(path("Docs/a.txt").as_path(), b"a");
                let first = test_commit_tree(&instance, "First").await.revision();
                fs::rename(path("Docs"), path("DOCS")).expect("Failed to rename the directory");
                let second = commit_case_renames(&instance, "Second").await;
                sync_to(&instance, first, false).await;
                fs::rename(path("Docs"), path("docs.tmp")).expect("Failed to rename the directory");
                fs::rename(path("docs.tmp"), path("docs")).expect("Failed to rename the directory");

                sync_to(&instance, second, false).await;

                assert_eq!(
                    working_tree(instance.path.as_path()),
                    [
                        ("DOCS".to_string(), None),
                        ("DOCS/a.txt".to_string(), Some(b"a".to_vec())),
                    ]
                    .into()
                );
                assert_scan_is_clean(&instance).await;
            }))
            .await
            .expect("Test task failed");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sync_explicit_revision() {
        let (_immutable_store, _mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let repository_id = RepositoryId::from(uuid::Uuid::now_v7());
        let tempdir = generate_tempdir();
        let temp_path = tempdir.to_path_buf();
        let path = temp_path.clone();

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                std::fs::create_dir_all(path.as_path()).expect("Create directory failed");
                let write_token = repository::RepositoryWriteToken::acquire(path.as_path()).await;
                let repository = repository::create_local(
                    path.as_path(),
                    &write_token,
                    repository_id,
                    Context::from(uuid::Uuid::now_v7()),
                    branch::DEFAULT_DEFAULT_NAME.to_string(),
                    repository::RepositoryConfig::default(),
                    false,
                )
                .await
                .expect("Failed to create repository");

                let file_path = path.as_path().join("test.file");
                {
                    let mut file = std::fs::File::options()
                        .create(true)
                        .truncate(true)
                        .read(true)
                        .write(true)
                        .open(file_path.as_path())
                        .expect("Failed to create test file");
                    file.write_all(&[0, 1, 2, 3, 4])
                        .expect("Failed to write test file");
                }

                let _signature = file::stage::stage(
                    repository.clone(),
                    &write_token,
                    LoreArray::from_vec(vec![LoreString::from(&path)]),
                    StageOptions {
                        case_change: stage::StageCaseChange::Error,
                        node_flags: NodeFlags::NoFlags,
                        file_id: None,
                        no_children: false,
                        scan: true,
                    },
                )
                .await
                .expect("Failed to stage file");

                let options = CommitOptions {
                    message: String::new(),
                    link_messages: std::collections::HashMap::new(),
                    link: None,
                    layer_messages: std::collections::HashMap::new(),
                    layer: None,
                };
                let first_signature =
                    commit::commit_boxed(repository.clone(), &write_token, options)
                        .await
                        .expect("Failed to commit revision");

                let other_file_path = path.as_path().join("second.test.file");
                {
                    let mut file = std::fs::File::options()
                        .create(true)
                        .truncate(true)
                        .read(true)
                        .write(true)
                        .open(other_file_path.as_path())
                        .expect("Failed to create test file");
                    file.write_all(&[0, 1, 2, 3, 4])
                        .expect("Failed to write test file");
                }

                let _signature = file::stage::stage(
                    repository.clone(),
                    &write_token,
                    LoreArray::from_vec(vec![LoreString::from(&path)]),
                    StageOptions {
                        case_change: stage::StageCaseChange::Error,
                        node_flags: NodeFlags::NoFlags,
                        file_id: None,
                        no_children: false,
                        scan: true,
                    },
                )
                .await
                .expect("Failed to stage file");

                let options = CommitOptions {
                    message: String::new(),
                    link_messages: std::collections::HashMap::new(),
                    link: None,
                    layer_messages: std::collections::HashMap::new(),
                    layer: None,
                };
                let second_signature =
                    commit::commit_boxed(repository.clone(), &write_token, options)
                        .await
                        .expect("Failed to commit revision");

                // Sync back to first revision
                sync::sync_boxed(
                    repository.clone(),
                    &write_token,
                    SyncOptions {
                        revision: Some(first_signature.to_string()),
                        filter_mode: lore_revision::filter::FilterMode::Full,
                        ..Default::default()
                    },
                )
                .await
                .expect("Failed to sync back to first revision");

                // Verify file added in first revision is still there
                assert!(
                    fs::metadata(file_path.as_path())
                        .expect("Failed to find first file as expected")
                        .is_file()
                );

                // Verify file added in second revision is gone
                fs::metadata(other_file_path.as_path()).expect_err(
                    "File added in second revision was not removed as expected after sync back",
                );

                // Sync forward to second revision
                sync::sync_boxed(
                    repository.clone(),
                    &write_token,
                    SyncOptions {
                        revision: Some(second_signature.to_string()),
                        filter_mode: lore_revision::filter::FilterMode::Full,
                        ..Default::default()
                    },
                )
                .await
                .expect("Failed to sync forward to second revision");

                // Verify file added in first revision is still there
                assert!(
                    fs::metadata(file_path.as_path())
                        .expect("Failed to find first file as expected")
                        .is_file()
                );

                // Verify file added in second revision is restored
                assert!(
                    fs::metadata(other_file_path.as_path())
                        .expect("Failed to find first file as expected")
                        .is_file()
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// The node a scan recorded for an untracked file leaves the staged tree once an ignore rule
    /// excludes the file.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_scanned_untracked_entry_drops_out_once_ignored() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let instance = test_repository_create(
                    immutable_store.clone(),
                    mutable_store.clone(),
                    RepositoryId::from(uuid::Uuid::now_v7()),
                )
                .await;
                test_file_write(instance.path.join("seed.txt").as_path(), b"seed");
                test_commit_tree(&instance, "First").await;

                test_file_write(instance.path.join("built.log").as_path(), b"log");

                let (current, staged) = test_anchor_states(&instance.repository).await;
                test_scan(instance.repository.clone(), staged.clone(), current.clone()).await;
                assert!(
                    !children_named(&instance.repository, &staged, ROOT_NODE, "built.log")
                        .await
                        .is_empty(),
                    "the scan records the untracked file"
                );

                let ignoring = test_filter_context(
                    &instance,
                    immutable_store,
                    mutable_store,
                    &["built.log"],
                    &[],
                );
                test_scan(ignoring, staged.clone(), current).await;
                assert!(
                    children_named(&instance.repository, &staged, ROOT_NODE, "built.log")
                        .await
                        .is_empty(),
                    "its node leaves the staged tree once the file is ignored"
                );
            }))
            .await
            .expect("Test task failed");
    }

    const MOVED: &str = "moved.txt";
    const MOVED_CONTENT: &[u8] = b"moved";
    const ELSEWHERE: &str = "Elsewhere";

    /// A deleted directory goes whole where a file in a directory nested in it is moved elsewhere:
    /// the nested directory holds the file until the move runs, and goes once it has.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_deleted_directory_goes_with_a_nested_directory_a_file_is_moved_out_of() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let instance = test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                )
                .await;
                let directory = instance.path.join(PLUGIN);
                let nested = directory.join("Sub");
                let elsewhere = instance.path.join(ELSEWHERE);
                fs::create_dir_all(nested.as_path()).expect("Failed to create the directory");
                test_file_write(nested.join(MOVED).as_path(), MOVED_CONTENT);
                let first = test_commit_tree(&instance, "First").await.revision();

                fs::create_dir_all(elsewhere.as_path()).expect("Failed to create the destination");
                fs::rename(nested.join(MOVED), elsewhere.join(MOVED))
                    .expect("Failed to move the file");
                file::stage::stage_move(
                    instance.repository.clone(),
                    &instance.write_token,
                    nested.join(MOVED).to_string_lossy().into_owned(),
                    elsewhere.join(MOVED).to_string_lossy().into_owned(),
                    StageOptions {
                        scan: true,
                        ..Default::default()
                    },
                )
                .await
                .expect("Failed to stage the move");
                fs::remove_dir_all(directory.as_path()).expect("Failed to remove the directory");
                file::stage::stage(
                    instance.repository.clone(),
                    &instance.write_token,
                    LoreArray::from_vec(vec![LoreString::from(&directory)]),
                    StageOptions {
                        scan: true,
                        ..Default::default()
                    },
                )
                .await
                .expect("Failed to stage the directory delete");
                let second = test_commit(&instance, "Second").await.revision();
                sync_to(&instance, first, false).await;

                let (changes, _) = lore_revision::state::diff_collect_subtrees(
                    instance.repository.clone(),
                    lore_revision::state::State::deserialize(instance.repository.clone(), first)
                        .await
                        .expect("The first revision"),
                    instance.repository.clone(),
                    lore_revision::state::State::deserialize(instance.repository.clone(), second)
                        .await
                        .expect("The second revision"),
                    lore_revision::state::diff::DiffFlags::empty(),
                    lore_revision::filter::FilterMode::Full,
                )
                .await
                .expect("The diff listing subtrees");
                assert!(
                    changes
                        .iter()
                        .any(|change| change.action == lore_revision::change::FileAction::Move),
                    "The file moves out of the deleted directory: {changes:?}"
                );

                sync_to(&instance, second, false).await;

                assert_eq!(
                    fs::read(elsewhere.join(MOVED)).expect("The moved file"),
                    MOVED_CONTENT
                );
                assert!(
                    !directory.exists(),
                    "The directory goes with the one nested in it"
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// What stands in the way of a case-only rename a sync applies, at the path the revision puts
    /// `b.txt` at: an untracked file holding the content the file under the old spelling holds
    /// (`Identical`), the content the revision puts there (`Incoming`), or neither (`Differing`), or
    /// an untracked directory holding a file (`Directory`).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum InTheWay {
        Differing,
        Identical,
        Incoming,
        Directory,
    }

    /// The content the revision of [`assert_a_case_rename_synced_onto_an_untracked_file_as`] that
    /// changes `b.txt` gives it.
    const B_CHANGED: &[u8] = b"b changed";

    /// Commits a revision holding `Docs/a.txt`, `Docs/b.txt` and `Docs/c.txt`, each holding its
    /// own name, and one renaming in case alone the directory to `DOCS`, or where `directory` is
    /// false the file `Docs/b.txt` to `Docs/B.txt`, and syncs the instance back to the first. The
    /// working tree then also holds, untracked, what `in_the_way` describes at the new spelling of
    /// `b.txt`, and `untracked.txt` beside it. Syncs to the second revision, forced where `forced`
    /// says, and checks the decided outcome:
    ///
    /// - Not forced, with a file of differing content or a directory in the way, the sync fails
    ///   for local modifications and the working tree is as it was.
    /// - Not forced, with a file of the old spelling's or the revision's content in the way, the
    ///   sync succeeds.
    /// - Forced, with a file in the way, the sync succeeds and the revision's file replaces it.
    ///
    /// A sync that succeeds leaves the revision's files under its spelling, with their committed
    /// content, nothing under the old spelling, and `untracked.txt` where it was. Only a
    /// case-sensitive file system holds the two spellings side by side.
    async fn assert_a_case_rename_synced_onto_an_untracked_file(
        directory: bool,
        in_the_way: InTheWay,
        forced: bool,
    ) {
        assert_a_case_rename_synced_onto_an_untracked_file_as(
            directory, in_the_way, forced, false, b"b.txt",
        )
        .await;
    }

    /// [`assert_a_case_rename_synced_onto_an_untracked_file`], where the second revision gives
    /// `b.txt` the content `b_content`, its own name where it leaves it unchanged, and as a dry
    /// run where `dry_run` says so: the dry run fails where the sync fails, succeeds where it
    /// succeeds, and changes nothing in the working tree. With a directory in the way, a forced
    /// sync succeeds: the recovery from the refused rename removes the directory under the new
    /// spelling with the untracked entries in it, and renames the old spelling to the new one.
    async fn assert_a_case_rename_synced_onto_an_untracked_file_as(
        directory: bool,
        in_the_way: InTheWay,
        forced: bool,
        dry_run: bool,
        b_content: &'static [u8],
    ) {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let instance = Box::pin(test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                ))
                .await;
                if case_insensitive(&instance.path) {
                    return;
                }
                let path = |relative: &str| instance.path.join(relative);
                fs::create_dir_all(path("Docs")).expect("Failed to create the directory");
                for name in ["a.txt", "b.txt", "c.txt"] {
                    test_file_write(path(&format!("Docs/{name}")).as_path(), name.as_bytes());
                }
                let first = test_commit_tree(&instance, "First").await.revision();
                let (renamed, spelled) = if directory {
                    ("DOCS", ["DOCS/a.txt", "DOCS/b.txt", "DOCS/c.txt"])
                } else {
                    ("Docs/B.txt", ["Docs/a.txt", "Docs/B.txt", "Docs/c.txt"])
                };
                let old = if directory { "Docs" } else { "Docs/b.txt" };
                fs::rename(path(old), path(renamed)).expect("Failed to rename in case");
                test_file_write(path(spelled[1]).as_path(), b_content);
                let second = commit_case_renames(&instance, "Second").await;
                sync_to(&instance, first, false).await;

                let new_directory = if directory { "DOCS" } else { "Docs" };
                fs::create_dir_all(path(new_directory)).expect("Failed to create the directory");
                match in_the_way {
                    InTheWay::Differing => test_file_write(path(spelled[1]).as_path(), b"local b"),
                    InTheWay::Identical => test_file_write(path(spelled[1]).as_path(), b"b.txt"),
                    InTheWay::Incoming => test_file_write(path(spelled[1]).as_path(), b_content),
                    InTheWay::Directory => {
                        fs::create_dir_all(path(spelled[1]))
                            .expect("Failed to create the directory");
                        test_file_write(path(&format!("{}/x.txt", spelled[1])).as_path(), b"x");
                    }
                }
                let untracked = format!("{new_directory}/untracked.txt");
                test_file_write(path(&untracked).as_path(), b"untracked");
                let before = working_tree(instance.path.as_path());

                let sync = sync::sync_boxed(
                    instance.repository.clone(),
                    &instance.write_token,
                    SyncOptions {
                        revision: Some(second.to_string()),
                        ..Default::default()
                    },
                );
                let synced = if forced || dry_run {
                    let execution = test_execution_with(lore_revision::interface::LoreGlobalArgs {
                        force: u8::from(forced),
                        dry_run: u8::from(dry_run),
                        ..Default::default()
                    });
                    LORE_CONTEXT.scope(execution, sync).await
                } else {
                    sync.await
                };

                let after = working_tree(instance.path.as_path());
                if !forced && matches!(in_the_way, InTheWay::Differing | InTheWay::Directory) {
                    assert!(
                        synced
                            .as_ref()
                            .is_err_and(|err| err.is_local_modifications()),
                        "the sync must fail for local modifications: {synced:?}, {after:?}"
                    );
                    assert_eq!(after, before, "the failed sync changed the working tree");
                    return;
                }
                assert!(
                    synced.is_ok(),
                    "the sync must succeed: {synced:?}, {after:?}"
                );
                if dry_run {
                    assert_eq!(after, before, "the dry run changed the working tree");
                    return;
                }
                let mut expected = std::collections::BTreeMap::new();
                for directory in ["Docs", new_directory] {
                    expected.insert(directory.to_string(), None);
                }
                for (file, content) in spelled.iter().zip([&b"a.txt"[..], b_content, b"c.txt"]) {
                    expected.insert((*file).to_string(), Some(content.to_vec()));
                }
                if in_the_way != InTheWay::Directory {
                    expected.insert(untracked, Some(b"untracked".to_vec()));
                }
                if directory {
                    expected.remove("Docs");
                }
                assert_eq!(after, expected);
            }))
            .await
            .expect("Test task failed");
    }

    /// Commits a revision holding `Docs/a.txt`, `Docs/b.txt` and `Docs/c.txt` and one renaming the
    /// directory in case alone to `DOCS`, and syncs the instance back to the first. The working
    /// tree then also holds, untracked, `DOCS/untracked.txt` and a file in `DOCS` whose name is not
    /// text. A sync to the second revision, plain and forced, succeeds, leaves the revision's files
    /// under `DOCS`, nothing under `Docs`, and both untracked files where they were. Only a
    /// case-sensitive file system that takes such a name holds the layout.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_sync_of_a_directory_case_rename_onto_a_name_that_is_not_text_keeps_it() {
        for forced in [false, true] {
            let (immutable_store, mutable_store, execution) =
                test_store_create().await.expect("Failed to create stores");

            #[allow(clippy::disallowed_methods)]
            runtime()
                .spawn(LORE_CONTEXT.scope(execution, async move {
                    use std::os::unix::ffi::OsStrExt;
                    let instance = Box::pin(test_repository_create(
                        immutable_store,
                        mutable_store,
                        RepositoryId::from(uuid::Uuid::now_v7()),
                    ))
                    .await;
                    if case_insensitive(&instance.path) {
                        return;
                    }
                    let path = |relative: &str| instance.path.join(relative);
                    fs::create_dir_all(path("Docs")).expect("Failed to create the directory");
                    for name in ["a.txt", "b.txt", "c.txt"] {
                        test_file_write(path(&format!("Docs/{name}")).as_path(), name.as_bytes());
                    }
                    let first = test_commit_tree(&instance, "First").await.revision();
                    fs::rename(path("Docs"), path("DOCS")).expect("Failed to rename in case");
                    let second = commit_case_renames(&instance, "Second").await;
                    sync_to(&instance, first, false).await;

                    fs::create_dir_all(path("DOCS")).expect("Failed to create the directory");
                    test_file_write(path("DOCS/untracked.txt").as_path(), b"untracked");
                    let untextual = path("DOCS").join(std::ffi::OsStr::from_bytes(b"bin\xff"));
                    if fs::write(&untextual, b"bytes").is_err() {
                        return;
                    }

                    let sync = sync::sync_boxed(
                        instance.repository.clone(),
                        &instance.write_token,
                        SyncOptions {
                            revision: Some(second.to_string()),
                            ..Default::default()
                        },
                    );
                    let synced = if forced {
                        let execution =
                            test_execution_with(lore_revision::interface::LoreGlobalArgs {
                                force: 1,
                                ..Default::default()
                            });
                        LORE_CONTEXT.scope(execution, sync).await
                    } else {
                        sync.await
                    };

                    let after = working_tree(instance.path.as_path());
                    assert!(
                        synced.is_ok(),
                        "forced {forced}: the sync must succeed: {synced:?}, {after:?}"
                    );
                    let mut expected = std::collections::BTreeMap::new();
                    expected.insert("DOCS".to_string(), None);
                    for name in ["a.txt", "b.txt", "c.txt"] {
                        expected.insert(format!("DOCS/{name}"), Some(name.as_bytes().to_vec()));
                    }
                    expected.insert(
                        "DOCS/untracked.txt".to_string(),
                        Some(b"untracked".to_vec()),
                    );
                    expected.insert(
                        untextual
                            .strip_prefix(&instance.path)
                            .expect("below the instance")
                            .to_string_lossy()
                            .into_owned(),
                        Some(b"bytes".to_vec()),
                    );
                    assert_eq!(after, expected, "forced {forced}");
                }))
                .await
                .expect("Test task failed");
        }
    }

    /// A sync, not forced, of a directory's rename in case alone onto an untracked directory under
    /// the new spelling holding a file of other content at a path the revision puts a file at,
    /// fails and changes nothing ([`assert_a_case_rename_synced_onto_an_untracked_file`]).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_sync_of_a_directory_case_rename_onto_a_differing_untracked_file_fails() {
        assert_a_case_rename_synced_onto_an_untracked_file(true, InTheWay::Differing, false).await;
    }

    /// A sync, not forced, of a directory's rename in case alone onto an untracked directory under
    /// the new spelling holding a file of the revision's content at a path the revision puts it
    /// at, succeeds and keeps the other untracked file there
    /// ([`assert_a_case_rename_synced_onto_an_untracked_file`]).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_sync_of_a_directory_case_rename_onto_an_identical_untracked_file_succeeds() {
        assert_a_case_rename_synced_onto_an_untracked_file(true, InTheWay::Identical, false).await;
    }

    /// A forced sync of a directory's rename in case alone onto an untracked directory under the
    /// new spelling holding a file of other content at a path the revision puts a file at,
    /// replaces that file and keeps the other untracked file there
    /// ([`assert_a_case_rename_synced_onto_an_untracked_file`]).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_forced_sync_of_a_directory_case_rename_onto_an_untracked_file_replaces_it() {
        assert_a_case_rename_synced_onto_an_untracked_file(true, InTheWay::Differing, true).await;
    }

    /// A sync, not forced, of a file's rename in case alone onto an untracked file of other
    /// content under the new spelling fails and changes nothing
    /// ([`assert_a_case_rename_synced_onto_an_untracked_file`]).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_sync_of_a_file_case_rename_onto_a_differing_untracked_file_fails() {
        assert_a_case_rename_synced_onto_an_untracked_file(false, InTheWay::Differing, false).await;
    }

    /// A sync, not forced, of a file's rename in case alone onto an untracked file of the
    /// revision's content under the new spelling succeeds and keeps the other untracked file
    /// beside it ([`assert_a_case_rename_synced_onto_an_untracked_file`]).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_sync_of_a_file_case_rename_onto_an_identical_untracked_file_succeeds() {
        assert_a_case_rename_synced_onto_an_untracked_file(false, InTheWay::Identical, false).await;
    }

    /// A forced sync of a file's rename in case alone onto an untracked file of other content
    /// under the new spelling replaces it and keeps the other untracked file beside it
    /// ([`assert_a_case_rename_synced_onto_an_untracked_file`]).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_forced_sync_of_a_file_case_rename_onto_an_untracked_file_replaces_it() {
        assert_a_case_rename_synced_onto_an_untracked_file(false, InTheWay::Differing, true).await;
    }

    /// A sync, not forced, of a revision that renames a directory in case alone and changes a file
    /// in it, onto an untracked directory under the new spelling holding that file with the
    /// content the revision puts there or the content the old spelling holds, succeeds and leaves
    /// the revision's content; holding other content, it fails and changes nothing; and a dry run
    /// of each answers as the sync does and changes nothing
    /// ([`assert_a_case_rename_synced_onto_an_untracked_file_as`]).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_sync_of_a_directory_case_rename_that_changes_a_file_compares_it_to_both_contents() {
        for in_the_way in [InTheWay::Incoming, InTheWay::Identical, InTheWay::Differing] {
            for dry_run in [false, true] {
                assert_a_case_rename_synced_onto_an_untracked_file_as(
                    true, in_the_way, false, dry_run, B_CHANGED,
                )
                .await;
            }
        }
    }

    /// A forced sync of a revision that renames a directory in case alone and changes a file in it,
    /// onto an untracked directory under the new spelling holding that file with the content the
    /// revision puts there, the content the old spelling holds or other content, succeeds, writes
    /// the revision's content there and keeps the other untracked file
    /// ([`assert_a_case_rename_synced_onto_an_untracked_file_as`]).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_forced_sync_of_a_directory_case_rename_that_changes_a_file_writes_its_content() {
        for in_the_way in [InTheWay::Incoming, InTheWay::Identical, InTheWay::Differing] {
            assert_a_case_rename_synced_onto_an_untracked_file_as(
                true, in_the_way, true, false, B_CHANGED,
            )
            .await;
        }
    }

    /// A sync of a directory's rename in case alone onto an untracked directory under the new
    /// spelling holding a directory at the path the revision puts a file at: not forced, it fails
    /// and changes nothing; forced, it succeeds, the recovery from the refused rename removes the
    /// directory under the new spelling with every untracked entry in it, and the revision's files
    /// stand under the new spelling only
    /// ([`assert_a_case_rename_synced_onto_an_untracked_file_as`]).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_sync_of_a_directory_case_rename_onto_a_directory_at_a_file_path() {
        for forced in [false, true] {
            assert_a_case_rename_synced_onto_an_untracked_file(true, InTheWay::Directory, forced)
                .await;
        }
    }

    /// A sync, not forced, of a revision that renames the directory `Docs` in case alone to
    /// `DOCS`, where `Docs/b.txt` holds a local edit and an untracked `DOCS/b.txt` holds the
    /// content the revision puts there: the sync succeeds, the local edit stands at `DOCS/b.txt`,
    /// the other files hold their committed content beside `untracked.txt`, and no `Docs` is
    /// left. Only a case-sensitive file system holds the two spellings side by side.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_sync_of_a_directory_case_rename_moves_a_local_edit_over_the_revisions_content() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let instance = Box::pin(test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                ))
                .await;
                if case_insensitive(&instance.path) {
                    return;
                }
                let path = |relative: &str| instance.path.join(relative);
                fs::create_dir_all(path("Docs")).expect("Failed to create the directory");
                for name in ["a.txt", "b.txt", "c.txt"] {
                    test_file_write(path(&format!("Docs/{name}")).as_path(), name.as_bytes());
                }
                let first = test_commit_tree(&instance, "First").await.revision();
                fs::rename(path("Docs"), path("DOCS")).expect("Failed to rename in case");
                let second = commit_case_renames(&instance, "Second").await;
                sync_to(&instance, first, false).await;

                test_file_write(path("Docs/b.txt").as_path(), b"local edit");
                fs::create_dir_all(path("DOCS")).expect("Failed to create the directory");
                test_file_write(path("DOCS/b.txt").as_path(), b"b.txt");
                test_file_write(path("DOCS/untracked.txt").as_path(), b"untracked");

                let synced = sync::sync_boxed(
                    instance.repository.clone(),
                    &instance.write_token,
                    SyncOptions {
                        revision: Some(second.to_string()),
                        ..Default::default()
                    },
                )
                .await;

                let after = working_tree(instance.path.as_path());
                assert!(
                    synced.is_ok(),
                    "the sync must succeed: {synced:?}, {after:?}"
                );
                let mut expected = std::collections::BTreeMap::new();
                expected.insert("DOCS".to_string(), None);
                for (file, content) in [
                    ("DOCS/a.txt", &b"a.txt"[..]),
                    ("DOCS/b.txt", b"local edit"),
                    ("DOCS/c.txt", b"c.txt"),
                    ("DOCS/untracked.txt", b"untracked"),
                ] {
                    expected.insert(file.to_string(), Some(content.to_vec()));
                }
                assert_eq!(after, expected);
            }))
            .await
            .expect("Test task failed");
    }

    /// A sync with `forward_changes` of a revision that renames the directory `Docs` in case alone
    /// to `DOCS`, where an untracked `DOCS/b.txt` holds other content than `Docs/b.txt`: the sync
    /// succeeds and leaves the rename undone, the tracked files under `Docs` with their committed
    /// content and the untracked files under `DOCS` with theirs. Only a case-sensitive file system
    /// holds the two spellings side by side.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_sync_forwarding_changes_leaves_a_directory_case_rename_onto_a_differing_file() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let instance = Box::pin(test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                ))
                .await;
                if case_insensitive(&instance.path) {
                    return;
                }
                let path = |relative: &str| instance.path.join(relative);
                fs::create_dir_all(path("Docs")).expect("Failed to create the directory");
                for name in ["a.txt", "b.txt", "c.txt"] {
                    test_file_write(path(&format!("Docs/{name}")).as_path(), name.as_bytes());
                }
                let first = test_commit_tree(&instance, "First").await.revision();
                fs::rename(path("Docs"), path("DOCS")).expect("Failed to rename in case");
                let second = commit_case_renames(&instance, "Second").await;
                sync_to(&instance, first, false).await;

                fs::create_dir_all(path("DOCS")).expect("Failed to create the directory");
                test_file_write(path("DOCS/b.txt").as_path(), b"local b");
                test_file_write(path("DOCS/untracked.txt").as_path(), b"untracked");
                let before = working_tree(instance.path.as_path());

                let synced = sync::sync_boxed(
                    instance.repository.clone(),
                    &instance.write_token,
                    SyncOptions {
                        revision: Some(second.to_string()),
                        forward_changes: true,
                        ..Default::default()
                    },
                )
                .await;

                let after = working_tree(instance.path.as_path());
                assert!(
                    synced.is_ok(),
                    "the sync must succeed: {synced:?}, {after:?}"
                );
                assert_eq!(after, before);
                let mut expected = std::collections::BTreeMap::new();
                expected.insert("Docs".to_string(), None);
                expected.insert("DOCS".to_string(), None);
                for (file, content) in [
                    ("Docs/a.txt", &b"a.txt"[..]),
                    ("Docs/b.txt", b"b.txt"),
                    ("Docs/c.txt", b"c.txt"),
                    ("DOCS/b.txt", b"local b"),
                    ("DOCS/untracked.txt", b"untracked"),
                ] {
                    expected.insert(file.to_string(), Some(content.to_vec()));
                }
                assert_eq!(after, expected);
            }))
            .await
            .expect("Test task failed");
    }

    /// A merge of a branch that renames the directory `Docs` in case alone to `DOCS`, into a
    /// branch whose working tree holds an untracked `DOCS` with `b.txt` and `untracked.txt`: with
    /// `b.txt` of other content than the file it meets, the merge fails for local modifications
    /// and changes nothing; with the same content, it succeeds and leaves the files under `DOCS`
    /// beside `untracked.txt`, and no `Docs`. Only a case-sensitive file system holds the two
    /// spellings side by side.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_merge_of_a_directory_case_rename_onto_an_untracked_directory_checks_its_files() {
        let _ = test_store_create().await.expect("Failed to create stores");
        let offline =
            test_execution_with(lore_revision::interface::LoreGlobalArgs::default().set_offline());

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(offline, async move {
                for in_the_way in [InTheWay::Differing, InTheWay::Identical] {
                    let instance = Box::pin(local_repository()).await;
                    if case_insensitive(&instance.path) {
                        return;
                    }
                    let path = |relative: &str| instance.path.join(relative);
                    fs::create_dir_all(path("Docs")).expect("Failed to create the directory");
                    for name in ["a.txt", "b.txt", "c.txt"] {
                        test_file_write(path(&format!("Docs/{name}")).as_path(), name.as_bytes());
                    }
                    let first = test_commit_tree(&instance, "First").await.revision();
                    let (_, main) =
                        lore_revision::instance::load_current_anchor_boxed(&instance.repository)
                            .await
                            .expect("Failed to load the current anchor");
                    branch::create::create(
                        instance.repository.clone(),
                        &instance.write_token,
                        "feature".to_string(),
                        None,
                        String::new(),
                        None,
                        false,
                    )
                    .await
                    .expect("Failed to create the branch");
                    let (_, feature) =
                        lore_revision::instance::load_current_anchor_boxed(&instance.repository)
                            .await
                            .expect("Failed to load the current anchor");
                    fs::rename(path("Docs"), path("DOCS")).expect("Failed to rename in case");
                    commit_case_renames(&instance, "Rename in case").await;

                    sync_to(&instance, first, false).await;
                    lore_revision::instance::store_current_anchor_branch(
                        &instance.repository,
                        main,
                    )
                    .await
                    .expect("Failed to store the anchor branch");
                    lore_revision::instance::store_current_anchor(&instance.repository, first)
                        .await
                        .expect("Failed to store the anchor revision");
                    test_file_write(path("unrelated.txt").as_path(), b"main moves on");
                    file::stage::stage(
                        instance.repository.clone(),
                        &instance.write_token,
                        LoreArray::from_vec(vec![LoreString::from(&path("unrelated.txt"))]),
                        StageOptions::default(),
                    )
                    .await
                    .expect("Failed to stage the unrelated file");
                    test_commit(&instance, "Main moves on").await;
                    fs::create_dir_all(path("DOCS")).expect("Failed to create the directory");
                    let content: &[u8] = if in_the_way == InTheWay::Identical {
                        b"b.txt"
                    } else {
                        b"local b"
                    };
                    test_file_write(path("DOCS/b.txt").as_path(), content);
                    test_file_write(path("DOCS/untracked.txt").as_path(), b"untracked");
                    let before = working_tree(instance.path.as_path());

                    let merged = Box::pin(branch::merge::merge_start(
                        instance.repository.clone(),
                        &instance.write_token,
                        feature,
                        branch::merge::MergeStartOptions {
                            message: "merge feature into main".to_string(),
                            link_messages: std::collections::HashMap::new(),
                            no_commit: true,
                            scope: branch::merge::MergeScope::MainOnly,
                            inherit_metadata: lore_revision::metadata::MetadataInherit::default(),
                            metadata: Default::default(),
                        },
                    ))
                    .await;

                    let after = working_tree(instance.path.as_path());
                    if in_the_way == InTheWay::Differing {
                        assert!(
                            merged
                                .as_ref()
                                .is_err_and(|err| err.is_local_modifications()),
                            "the merge must fail for local modifications: {merged:?}, {after:?}"
                        );
                        assert_eq!(after, before, "the failed merge changed the working tree");
                        continue;
                    }
                    assert!(
                        merged.is_ok(),
                        "the merge must succeed: {merged:?}, {after:?}"
                    );
                    let mut expected = std::collections::BTreeMap::new();
                    expected.insert("DOCS".to_string(), None);
                    for name in ["a.txt", "b.txt", "c.txt"] {
                        expected.insert(format!("DOCS/{name}"), Some(name.as_bytes().to_vec()));
                    }
                    expected.insert(
                        "DOCS/untracked.txt".to_string(),
                        Some(b"untracked".to_vec()),
                    );
                    expected.insert("unrelated.txt".to_string(), Some(b"main moves on".to_vec()));
                    assert_eq!(after, expected);
                }
            }))
            .await
            .expect("Test task failed");
    }

    /// A dry run of each sync of a rename in case alone onto an untracked entry, of a directory
    /// and of a file, forced and not, with content alike and other content in the way, fails where
    /// the sync fails and changes nothing in the working tree
    /// ([`assert_a_case_rename_synced_onto_an_untracked_file_as`]).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dry_run_of_a_case_rename_onto_an_untracked_entry_changes_nothing() {
        for directory in [true, false] {
            for in_the_way in [InTheWay::Differing, InTheWay::Identical] {
                for forced in [false, true] {
                    assert_a_case_rename_synced_onto_an_untracked_file_as(
                        directory, in_the_way, forced, true, b"b.txt",
                    )
                    .await;
                }
            }
        }
    }

    /// A revision adding a file, or a directory holding a file, below `dir` under each name the
    /// read path refuses syncs as one without it: the node is skipped and nothing is written for
    /// it. The same revision under a valid name writes it.
    #[test]
    fn a_sync_skips_a_node_under_any_name_the_read_path_refuses() {
        runtime().block_on(LORE_CONTEXT.scope(setup_test_execution(), async {
            let names: [&[u8]; 15] = [
                b"fine", b"", b"C:", b".", b"..", b"a/b", b"a\\b", b"/", b"a.", b"a ", b"a:",
                b"a:$DATA", b"a\0b", b".lore", b"\xff",
            ];
            for planted_directory in [false, true] {
                for name in &names {
                    let (immutable_store, mutable_store, _execution) =
                        test_store_create().await.expect("stores");
                    let instance = test_repository_create(
                        immutable_store,
                        mutable_store,
                        RepositoryId::from(uuid::Uuid::now_v7()),
                    )
                    .await;
                    fs::create_dir(instance.path.join("dir")).expect("the fixture");
                    test_file_write(&instance.path.join("alpha"), b"alpha");
                    test_file_write(&instance.path.join("dir/keep.txt"), b"keep");
                    test_file_write(&instance.path.join("dir/planted.txt"), b"planted");
                    let first = test_commit_tree(&instance, "First").await;
                    let repository = instance.repository.clone();
                    let added_path = if planted_directory {
                        fs::create_dir(instance.path.join("dir/newdir")).expect("the fixture");
                        test_file_write(&instance.path.join("dir/newdir/inside.txt"), b"inside");
                        "dir/newdir"
                    } else {
                        test_file_write(&instance.path.join("dir/new.txt"), b"new");
                        "dir/new.txt"
                    };
                    let second = test_commit_tree(&instance, "Second").await;
                    let next = lore_revision::state::State::deserialize(
                        repository.clone(),
                        second.revision(),
                    )
                    .await
                    .expect("the fixture");
                    let added = next
                        .find_node_link(repository.clone(), added_path)
                        .await
                        .expect("the fixture")
                        .node;
                    next.plant_node_name_for_tests(repository.clone(), added, name)
                        .await;
                    sync::sync_boxed(
                        repository.clone(),
                        &instance.write_token,
                        SyncOptions {
                            revision: Some(first.revision().to_string()),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("back to the first");
                    let revision = next
                        .serialize(repository.clone(), &instance.write_token)
                        .await
                        .expect("the fixture");
                    sync::sync_boxed(
                        repository.clone(),
                        &instance.write_token,
                        SyncOptions {
                            revision: Some(revision.to_string()),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap_or_else(|err| panic!("{name:?}: {err}"));
                    let mut expected = vec!["alpha", "dir", "dir/keep.txt", "dir/planted.txt"];
                    if *name == b"fine" {
                        expected.push("dir/fine");
                        if planted_directory {
                            expected.push("dir/fine/inside.txt");
                        }
                        expected.sort_unstable();
                    }
                    assert_eq!(
                        working_tree(&instance.path)
                            .keys()
                            .map(String::as_str)
                            .collect::<Vec<_>>(),
                        expected,
                        "{name:?}"
                    );
                }
            }
        }));
    }
}
