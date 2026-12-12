// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)] // Test fixture writes; not subject to repository write-token discipline.

    use std::io::Write;
    use std::sync::Arc;

    use lore_base::runtime::LORE_CONTEXT;
    use lore_base::runtime::runtime;
    use lore_base::types::Context;
    use lore_base::types::Hash;
    use lore_revision::branch;
    use lore_revision::commit;
    use lore_revision::commit::CommitOptions;
    use lore_revision::file;
    use lore_revision::instance;
    use lore_revision::interface::ExecutionContext;
    use lore_revision::interface::LoreArray;
    use lore_revision::interface::LoreGlobalArgs;
    use lore_revision::interface::LoreString;
    use lore_revision::lore::RepositoryId;
    use lore_revision::lore_debug;
    use lore_revision::node;
    use lore_revision::node::NodeFlags;
    use lore_revision::relay::EventDispatcher;
    use lore_revision::repository;
    use lore_revision::repository::RepositoryContext;
    use lore_revision::repository::TEMP_FILE_EXTENSION;
    use lore_revision::stage;
    use lore_revision::stage::StageOptions;
    use lore_revision::state;

    include!("helper.rs");

    /// The names the directory holds that fold to `name`, sorted, read straight off the
    /// filesystem: what these tests assert staging left the working tree spelling things.
    fn names_folding_to(directory: &std::path::Path, name: &str) -> Vec<String> {
        let folded = name.to_lowercase();
        let mut found: Vec<String> = std::fs::read_dir(directory)
            .expect("read the directory")
            .map(|entry| {
                entry
                    .expect("directory entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .filter(|held| held.to_lowercase() == folded)
            .collect();
        found.sort();
        found
    }

    #[tokio::test]
    async fn stage_dry_run_no_persist() {
        let repository_id = RepositoryId::from(uuid::Uuid::now_v7());
        let execution = setup_test_execution();

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                let tempdir = generate_tempdir();
                let path = tempdir.to_path_buf();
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
                .expect("Failed to initialize repository");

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

                let _ = file::stage::stage(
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
                .expect("Failed to stage initial file");

                let options = CommitOptions {
                    message: String::new(),
                    link_messages: std::collections::HashMap::new(),
                    link: None,
                    layer_messages: std::collections::HashMap::new(),
                    layer: None,
                };
                let committed_signature =
                    commit::commit_boxed(repository.clone(), &write_token, options)
                        .await
                        .expect("Failed to commit revision");

                {
                    let mut file = std::fs::File::options()
                        .write(true)
                        .truncate(true)
                        .open(file_path.as_path())
                        .expect("Failed to reopen test file");
                    file.write_all(&[5, 6, 7, 8, 9])
                        .expect("Failed to modify test file");
                }

                let dry_run_execution = std::sync::Arc::new(ExecutionContext::new_client(
                    LoreGlobalArgs {
                        dry_run: 1,
                        ..Default::default()
                    },
                    EventDispatcher::no_dispatch(),
                ));

                LORE_CONTEXT
                    .scope(
                        dry_run_execution,
                        file::stage::stage(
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
                        ),
                    )
                    .await
                    .expect("Dry-run stage failed");

                let staged_revision = instance::load_staged_revision(&repository)
                    .await
                    .ok()
                    .flatten();
                assert!(
                    staged_revision.is_none() || staged_revision == Some(committed_signature),
                    "Dry-run stage should not persist a new staged anchor"
                );

                let signature = file::stage::stage(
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
                .expect("Real stage after dry-run failed");

                assert_ne!(
                    signature, committed_signature,
                    "Real stage after dry-run should persist staged changes"
                );

                let staged_revision = instance::load_staged_revision(&repository)
                    .await
                    .ok()
                    .flatten()
                    .expect("Real stage should persist staged anchor");
                assert_eq!(staged_revision, signature);
            }))
            .await
            .expect("Test task failed");
    }

    #[tokio::test]
    async fn stage_non_exist() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let repository_id = RepositoryId::from(uuid::Uuid::now_v7());

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                let tempdir = generate_tempdir();
                let path = tempdir.to_path_buf();
                std::fs::create_dir_all(path.as_path()).expect("Create directory failed");
                let default_branch_id = Context::from(uuid::Uuid::now_v7());
                let write_token = repository::RepositoryWriteToken::acquire(path.as_path()).await;
                let created_repo = repository::create_local(
                    path.as_path(),
                    &write_token,
                    repository_id,
                    default_branch_id,
                    branch::DEFAULT_DEFAULT_NAME.to_string(),
                    repository::RepositoryConfig::default(),
                    false,
                )
                .await
                .expect("Failed to initialize repository");

                let repository = Arc::new(
                    RepositoryContext::new(
                        default_repository_creation_args(
                            immutable_store.clone(),
                            mutable_store.clone(),
                        )
                        .with_path(&path)
                        .with_id(repository_id)
                        .with_instance_id(created_repo.instance_id),
                    )
                    .with_write_token(write_token.share()),
                );

                lore_revision::instance::store_current_anchor_branch(
                    &repository,
                    default_branch_id,
                )
                .await
                .expect("Failed to store anchor branch");

                let paths = LoreArray::from_vec(vec![
                    LoreString::from("does.not.exist"),
                    LoreString::from("some/other/path"),
                ]);

                file::stage::stage(
                    repository.clone(),
                    &write_token,
                    paths,
                    StageOptions {
                        case_change: stage::StageCaseChange::Error,
                        node_flags: NodeFlags::NoFlags,
                        file_id: None,
                        no_children: false,
                        scan: true,
                    },
                )
                .await
                .expect("Stage of nonexisting file failed");
            }))
            .await
            .expect("Test task failed");
    }

    #[tokio::test]
    async fn stage_delete() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let repository_id = RepositoryId::from(uuid::Uuid::now_v7());

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                let tempdir = generate_tempdir();
                let path = tempdir.to_path_buf();
                std::fs::create_dir_all(path.as_path()).expect("Create directory failed");
                let default_branch_id = Context::from(uuid::Uuid::now_v7());
                let write_token = repository::RepositoryWriteToken::acquire(path.as_path()).await;
                let created_repo = repository::create_local(
                    path.as_path(),
                    &write_token,
                    repository_id,
                    default_branch_id,
                    branch::DEFAULT_DEFAULT_NAME.to_string(),
                    repository::RepositoryConfig::default(),
                    false,
                )
                .await
                .expect("Failed to initialize repository");

                let repository = Arc::new(
                    RepositoryContext::new(
                        default_repository_creation_args(
                            immutable_store.clone(),
                            mutable_store.clone(),
                        )
                        .with_path(&path)
                        .with_id(repository_id)
                        .with_instance_id(created_repo.instance_id),
                    )
                    .with_write_token(write_token.share()),
                );

                lore_revision::instance::store_current_anchor_branch(
                    &repository,
                    default_branch_id,
                )
                .await
                .expect("Failed to store anchor branch");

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

                let signature = file::stage::stage(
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

                let repository = Arc::new(
                    RepositoryContext::new(
                        default_repository_creation_args(
                            immutable_store.clone(),
                            mutable_store.clone(),
                        )
                        .with_path(&path)
                        .with_id(repository_id)
                        .with_instance_id(created_repo.instance_id),
                    )
                    .with_write_token(write_token.share()),
                );

                // Load the initial state and verify it has one node
                let state = state::State::deserialize(repository.clone(), signature)
                    .await
                    .expect("Failed to deserialize initial staged state");
                let tree = state
                    .tree(repository.clone())
                    .await
                    .expect("Failed to deserialize tree");
                assert_eq!(tree.block_count, 1);

                let block = state
                    .block(repository.clone(), 0)
                    .await
                    .expect("Failed to deserialize block");
                assert!(block.node(0).child().is_some());

                // Committed first: a file no commit holds has no delete to stage.
                commit::commit_boxed(
                    repository.clone(),
                    &write_token,
                    CommitOptions::new("Initial".to_string()),
                )
                .await
                .expect("Failed to commit test file");

                std::fs::remove_file(file_path.as_path()).expect("Failed to remove test file");

                let signature = file::stage::stage(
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
                .expect("Failed to stage file delete");

                // Load the final state and verify the file is staged for delete
                let state = state::State::deserialize(repository.clone(), signature)
                    .await
                    .expect("Failed to deserialize staged state");
                let tree = state
                    .tree(repository.clone())
                    .await
                    .expect("Failed to deserialize tree");
                assert_eq!(tree.block_count, 1);

                let block = state
                    .block(repository.clone(), 0)
                    .await
                    .expect("Failed to deserialize block");
                assert!(block.node(0).child().is_some());

                let node = block.node(block.node(0).child().unwrap() as usize);
                assert!(node.is_staged_delete());
            }))
            .await
            .expect("Test task failed");
    }

    #[tokio::test]
    async fn stage_error_case() {
        let repository_id = RepositoryId::from(uuid::Uuid::now_v7());

        let execution = setup_test_execution();

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                let tempdir = generate_tempdir();
                let path = tempdir.to_path_buf();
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
                .expect("Failed to initialize repository");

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

                let signature = file::stage::stage(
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

                // Load the initial state and verify it has one node
                let state = state::State::deserialize(repository.clone(), signature)
                    .await
                    .expect("Failed to deserialize initial staged state");
                let tree = state
                    .tree(repository.clone())
                    .await
                    .expect("Failed to deserialize tree");
                assert_eq!(tree.block_count, 1);

                let block = state
                    .block(repository.clone(), 0)
                    .await
                    .expect("Failed to deserialize block");
                assert!(block.node(0).child().is_some());

                std::fs::remove_file(file_path.as_path()).expect("Failed to remove test file");

                // Create test file that differs by case
                let file_path = path.as_path().join("test.File");
                {
                    let mut file = std::fs::File::options()
                        .create(true)
                        .truncate(true)
                        .read(true)
                        .write(true)
                        .open(file_path.as_path())
                        .expect("Failed to create test file");
                    file.write_all(&[0, 1, 2, 3, 4, 5])
                        .expect("Failed to write test file");
                }

                file::stage::stage(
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
                .expect_err("Case difference not detected as expected");
            }))
            .await
            .expect("Test task failed");
    }

    #[tokio::test]
    async fn stage_keep_case() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let repository_id = RepositoryId::from(uuid::Uuid::now_v7());

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                let tempdir = generate_tempdir();
                let path = tempdir.to_path_buf();
                std::fs::create_dir_all(path.as_path()).expect("Create directory failed");
                let default_branch_id = Context::from(uuid::Uuid::now_v7());
                let write_token = repository::RepositoryWriteToken::acquire(path.as_path()).await;
                let created_repo = repository::create_local(
                    path.as_path(),
                    &write_token,
                    repository_id,
                    default_branch_id,
                    branch::DEFAULT_DEFAULT_NAME.to_string(),
                    repository::RepositoryConfig::default(),
                    false,
                )
                .await
                .expect("Failed to initialize repository");

                let repository = Arc::new(
                    RepositoryContext::new(
                        default_repository_creation_args(
                            immutable_store.clone(),
                            mutable_store.clone(),
                        )
                        .with_path(&path)
                        .with_id(repository_id)
                        .with_instance_id(created_repo.instance_id),
                    )
                    .with_write_token(write_token.share()),
                );

                lore_revision::instance::store_current_anchor_branch(
                    &repository,
                    default_branch_id,
                )
                .await
                .expect("Failed to store anchor branch");

                let first_file_path = path.as_path().join("test.file");
                {
                    let mut file = std::fs::File::options()
                        .create(true)
                        .truncate(true)
                        .read(true)
                        .write(true)
                        .open(first_file_path.as_path())
                        .expect("Failed to create test file");
                    file.write_all(&[0, 1, 2, 3, 4])
                        .expect("Failed to write test file");
                }

                let signature = file::stage::stage(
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

                // Load the initial state and verify it has one node
                let state = state::State::deserialize(repository.clone(), signature)
                    .await
                    .expect("Failed to deserialize initial staged state");
                let tree = state
                    .tree(repository.clone())
                    .await
                    .expect("Failed to deserialize tree");
                assert_eq!(tree.block_count, 1);

                let block = state
                    .block(repository.clone(), 0)
                    .await
                    .expect("Failed to deserialize block");
                assert!(block.node(0).child().is_some());

                std::fs::remove_file(first_file_path.as_path())
                    .expect("Failed to remove test file");

                // Create test file that differs by case
                let second_file_path = path.as_path().join("test.File");
                {
                    let mut file = std::fs::File::options()
                        .create(true)
                        .truncate(true)
                        .read(true)
                        .write(true)
                        .open(second_file_path.as_path())
                        .expect("Failed to create test file");
                    file.write_all(&[0, 1, 2, 3, 4, 5])
                        .expect("Failed to write test file");
                }

                // Verify the file system was updated
                let updated_name = names_folding_to(path.as_path(), "Test.file");
                assert_eq!(updated_name.len(), 1);
                let updated_name = updated_name[0].clone();
                assert_eq!(updated_name, "test.File");

                file::stage::stage(
                    repository.clone(),
                    &write_token,
                    LoreArray::from_vec(vec![LoreString::from(&path)]),
                    StageOptions {
                        case_change: stage::StageCaseChange::Keep,
                        node_flags: NodeFlags::NoFlags,
                        file_id: None,
                        no_children: false,
                        scan: true,
                    },
                )
                .await
                .expect("Case difference not resolved as expected");

                // Verify the file system was updated
                let updated_name = names_folding_to(path.as_path(), "Test.file");
                assert_eq!(updated_name.len(), 1);
                let updated_name = updated_name[0].clone();
                assert_eq!(updated_name, "test.file");
            }))
            .await
            .expect("Test task failed");
    }

    #[tokio::test]
    async fn stage_keep_case_recursive() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let repository_id = RepositoryId::from(uuid::Uuid::now_v7());

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                let tempdir = generate_tempdir();
                let path = tempdir.to_path_buf();
                std::fs::create_dir_all(path.as_path()).expect("Create directory failed");
                let default_branch_id = Context::from(uuid::Uuid::now_v7());
                let write_token = repository::RepositoryWriteToken::acquire(path.as_path()).await;
                let created_repo = repository::create_local(
                    path.as_path(),
                    &write_token,
                    repository_id,
                    default_branch_id,
                    branch::DEFAULT_DEFAULT_NAME.to_string(),
                    repository::RepositoryConfig::default(),
                    false,
                )
                .await
                .expect("Failed to initialize repository");

                let repository = Arc::new(
                    RepositoryContext::new(
                        default_repository_creation_args(
                            immutable_store.clone(),
                            mutable_store.clone(),
                        )
                        .with_path(&path)
                        .with_id(repository_id)
                        .with_instance_id(created_repo.instance_id),
                    )
                    .with_write_token(write_token.share()),
                );

                lore_revision::instance::store_current_anchor_branch(
                    &repository,
                    default_branch_id,
                )
                .await
                .expect("Failed to store anchor branch");

                let first_directory_path = path.as_path().join("testDir");
                std::fs::create_dir_all(first_directory_path.as_path())
                    .expect("Create directory failed");
                let first_file_path = first_directory_path.as_path().join("teST.file");
                {
                    let mut file = std::fs::File::options()
                        .create(true)
                        .truncate(true)
                        .read(true)
                        .write(true)
                        .open(first_file_path.as_path())
                        .expect("Failed to create test file");
                    file.write_all(&[0, 1, 2, 3, 4])
                        .expect("Failed to write test file");
                }

                let stage_path = path.as_path().join("testdir").join("test.file");
                let signature = file::stage::stage(
                    repository.clone(),
                    &write_token,
                    LoreArray::from_vec(vec![LoreString::from(&stage_path)]),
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

                // Load the initial state and verify it has one node
                let state = state::State::deserialize(repository.clone(), signature)
                    .await
                    .expect("Failed to deserialize initial staged state");
                let tree = state
                    .tree(repository.clone())
                    .await
                    .expect("Failed to deserialize tree");
                assert_eq!(tree.block_count, 1);

                let block = state
                    .block(repository.clone(), 0)
                    .await
                    .expect("Failed to deserialize block");
                assert!(block.node(0).child().is_some());

                std::fs::remove_dir_all(first_directory_path.as_path())
                    .expect("Failed to remove test directory");

                // Create test directory and file that differs by case
                let second_directory_path = path.as_path().join("Testdir");
                std::fs::create_dir_all(second_directory_path.as_path())
                    .expect("Create directory failed");
                let second_file_path = second_directory_path.as_path().join("test.File");
                {
                    let mut file = std::fs::File::options()
                        .create(true)
                        .truncate(true)
                        .read(true)
                        .write(true)
                        .open(second_file_path.as_path())
                        .expect("Failed to create test file");
                    file.write_all(&[0, 1, 2, 3, 4, 5])
                        .expect("Failed to write test file");
                }

                // Verify the file system was updated
                let updated_name = names_folding_to(path.as_path(), "testdir");
                assert_eq!(updated_name.len(), 1);
                let updated_name = updated_name[0].clone();
                assert_eq!(updated_name, "Testdir");

                file::stage::stage(
                    repository.clone(),
                    &write_token,
                    LoreArray::from_vec(vec![LoreString::from(&path)]),
                    StageOptions {
                        case_change: stage::StageCaseChange::Keep,
                        node_flags: NodeFlags::NoFlags,
                        file_id: None,
                        no_children: false,
                        scan: true,
                    },
                )
                .await
                .expect("Case difference not resolved as expected");

                // Verify the file system was updated
                let updated_directory_name = names_folding_to(path.as_path(), "testdir");
                assert_eq!(updated_directory_name.len(), 1);
                let updated_directory_name = updated_directory_name[0].clone();
                assert_eq!(updated_directory_name, "testDir");
                let updated_file_name =
                    names_folding_to(first_directory_path.as_path(), "test.file");
                assert_eq!(updated_file_name.len(), 1);
                let updated_file_name = updated_file_name[0].clone();
                assert_eq!(updated_file_name, "teST.file");
            }))
            .await
            .expect("Test task failed");
    }

    #[tokio::test]
    async fn stage_rename_case() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let repository_id = RepositoryId::from(uuid::Uuid::now_v7());

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                let tempdir = generate_tempdir();
                let path = tempdir.to_path_buf();
                std::fs::create_dir_all(path.as_path()).expect("Create directory failed");
                let default_branch_id = Context::from(uuid::Uuid::now_v7());
                let write_token = repository::RepositoryWriteToken::acquire(path.as_path()).await;
                let created_repo = repository::create_local(
                    path.as_path(),
                    &write_token,
                    repository_id,
                    default_branch_id,
                    branch::DEFAULT_DEFAULT_NAME.to_string(),
                    repository::RepositoryConfig::default(),
                    false,
                )
                .await
                .expect("Failed to initialize repository");

                let repository = Arc::new(
                    RepositoryContext::new(
                        default_repository_creation_args(
                            immutable_store.clone(),
                            mutable_store.clone(),
                        )
                        .with_path(&path)
                        .with_id(repository_id)
                        .with_instance_id(created_repo.instance_id),
                    )
                    .with_write_token(write_token.share()),
                );

                lore_revision::instance::store_current_anchor_branch(
                    &repository,
                    default_branch_id,
                )
                .await
                .expect("Failed to store anchor branch");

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

                let signature = file::stage::stage(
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

                // Load the initial state and verify it has one node
                let state = state::State::deserialize(repository.clone(), signature)
                    .await
                    .expect("Failed to deserialize initial staged state");
                let tree = state
                    .tree(repository.clone())
                    .await
                    .expect("Failed to deserialize tree");
                assert_eq!(tree.block_count, 1);

                let block = state
                    .block(repository.clone(), 0)
                    .await
                    .expect("Failed to deserialize block");
                assert!(block.node(0).child().is_some());

                std::fs::remove_file(file_path.as_path()).expect("Failed to remove test file");

                // Create test file that differs by case
                let file_path = path.as_path().join("test.File");
                {
                    let mut file = std::fs::File::options()
                        .create(true)
                        .truncate(true)
                        .read(true)
                        .write(true)
                        .open(file_path.as_path())
                        .expect("Failed to create test file");
                    file.write_all(&[0, 1, 2, 3, 4, 5])
                        .expect("Failed to write test file");
                }

                // Verify the file system was updated
                let updated_name = names_folding_to(path.as_path(), "Test.file");
                assert_eq!(updated_name.len(), 1);
                let updated_name = updated_name[0].clone();
                assert_eq!(updated_name, "test.File");

                let signature = file::stage::stage(
                    repository.clone(),
                    &write_token,
                    LoreArray::from_vec(vec![LoreString::from(&path)]),
                    StageOptions {
                        case_change: stage::StageCaseChange::Rename,
                        node_flags: NodeFlags::NoFlags,
                        file_id: None,
                        no_children: false,
                        scan: true,
                    },
                )
                .await
                .expect("Case difference not resolved as expected");

                // Verify the file system was maintained
                let updated_name = names_folding_to(path.as_path(), "Test.file");
                assert_eq!(updated_name.len(), 1);
                let updated_name = updated_name[0].clone();
                assert_eq!(updated_name, "test.File");

                // Verify the state was updated
                let state = state::State::deserialize(repository.clone(), signature)
                    .await
                    .expect("Failed to deserialize staged state");

                let node_link = state
                    .find_node_link(repository.clone(), "Test.file")
                    .await
                    .expect("Failed to find staged node");

                assert!(node_link.is_valid());

                let node = state
                    .node(repository.clone(), node_link.node)
                    .await
                    .expect("Failed to load staged node");

                assert!(
                    node.is_staged_move(),
                    "Node is not staged moved as expected"
                );

                let block = state
                    .block_with_nametable(
                        repository.clone(),
                        node::NodeBlock::index(node_link.node),
                    )
                    .await
                    .expect("Failed to deserialize block");
                let node_name = block
                    .node_name_ref(node_link.node)
                    .expect("Invalid node name");

                assert_eq!(&*node_name, updated_name.as_str());
            }))
            .await
            .expect("Test task failed");
    }

    /// Two targets under one directory whose case the tree and the file system
    /// disagree about, staged together, which is the shape that has a shared
    /// ancestor to resolve once for both of them.
    ///
    /// Under `Keep` the staging renames that very directory as it goes, so
    /// anything resolved for it beforehand describes a directory that is no
    /// longer there. Both files have to arrive under the tree's case, and
    /// neither may be taken for a delete because the path it was resolved under
    /// stopped existing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_of_a_directory_two_targets_share() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let repository_id = RepositoryId::from(uuid::Uuid::now_v7());

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                let tempdir = generate_tempdir();
                let path = tempdir.to_path_buf();
                std::fs::create_dir_all(path.as_path()).expect("Create directory failed");
                let default_branch_id = Context::from(uuid::Uuid::now_v7());
                let write_token = repository::RepositoryWriteToken::acquire(path.as_path()).await;
                let created_repo = repository::create_local(
                    path.as_path(),
                    &write_token,
                    repository_id,
                    default_branch_id,
                    branch::DEFAULT_DEFAULT_NAME.to_string(),
                    repository::RepositoryConfig::default(),
                    false,
                )
                .await
                .expect("Failed to initialize repository");

                let repository = Arc::new(
                    RepositoryContext::new(
                        default_repository_creation_args(
                            immutable_store.clone(),
                            mutable_store.clone(),
                        )
                        .with_path(&path)
                        .with_id(repository_id)
                        .with_instance_id(created_repo.instance_id),
                    )
                    .with_write_token(write_token.share()),
                );

                lore_revision::instance::store_current_anchor_branch(
                    &repository,
                    default_branch_id,
                )
                .await
                .expect("Failed to store anchor branch");

                let directory = path.as_path().join("Assets");
                std::fs::create_dir(directory.as_path()).expect("Create directory failed");
                for name in ["first.file", "second.file"] {
                    let mut file = std::fs::File::options()
                        .create(true)
                        .truncate(true)
                        .write(true)
                        .open(directory.as_path().join(name))
                        .expect("Failed to create test file");
                    file.write_all(&[0, 1, 2])
                        .expect("Failed to write test file");
                }

                file::stage::stage(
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
                .expect("Failed to stage the tree");

                // The file system now disagrees with the tree about the
                // directory, and the targets are given in the file system's
                // case - so the given path, the file system and the node all
                // have to be reconciled, for a directory two targets share.
                let renamed = path.as_path().join("assets_renamed");
                std::fs::rename(directory.as_path(), renamed.as_path()).expect("rename away");
                let lowered = path.as_path().join("assets");
                std::fs::rename(renamed.as_path(), lowered.as_path()).expect("rename to lowercase");

                let signature = file::stage::stage(
                    repository.clone(),
                    &write_token,
                    LoreArray::from_vec(vec![
                        LoreString::from(&lowered.join("first.file")),
                        LoreString::from(&lowered.join("second.file")),
                    ]),
                    StageOptions {
                        case_change: stage::StageCaseChange::Keep,
                        node_flags: NodeFlags::NoFlags,
                        file_id: None,
                        no_children: false,
                        scan: false,
                    },
                )
                .await
                .expect("Case difference not resolved as expected");

                // Keep puts the file system back to what the tree holds, for the
                // directory and for everything that was under it.
                assert_eq!(
                    vec!["Assets".to_string()],
                    names_folding_to(path.as_path(), "assets")
                );
                let held = path.as_path().join("Assets");
                assert_eq!(
                    vec!["first.file".to_string()],
                    names_folding_to(&held, "first.file"),
                    "the first file must still be there, under the directory the tree names"
                );
                assert_eq!(
                    vec!["second.file".to_string()],
                    names_folding_to(&held, "second.file"),
                    "the second file must still be there, under the directory the tree names"
                );

                // And the tree holds one directory, not one per case variation that
                // was resolved along the way.
                let state = state::State::deserialize(repository.clone(), signature)
                    .await
                    .expect("Failed to deserialize the staged state");
                let root = state
                    .block(repository.clone(), 0)
                    .await
                    .expect("Failed to read the root block");
                let mut child = root.node(0).child();
                let mut children = Vec::new();
                while let Some(node) = child {
                    let block_index = node::NodeBlock::index(node);
                    let block = state
                        .block(repository.clone(), block_index)
                        .await
                        .expect("Failed to read a block");
                    block
                        .deserialize_nametable_for_tests(repository.clone())
                        .await
                        .expect("Failed to read a name table");
                    let index = node::Node::index(node);
                    children.push(
                        block
                            .node_name_clone(node)
                            .expect("Failed to read a node name"),
                    );
                    child = block.node(index).sibling();
                }
                assert_eq!(children, vec!["Assets".to_string()]);
                for name in ["first.file", "second.file"] {
                    let node_link = state
                        .find_node_link(repository.clone(), &format!("Assets/{name}"))
                        .await
                        .expect("Failed to find the node");
                    let node = state
                        .node(repository.clone(), node_link.node)
                        .await
                        .expect("Failed to load the node");
                    assert!(node.is_staged_add(), "{name} must stay staged as an add");
                    assert_eq!(
                        state
                            .node_path(repository.clone(), node_link.node)
                            .await
                            .expect("Failed to read the node path"),
                        format!("Assets/{name}")
                    );
                }
            }))
            .await
            .expect("Test task failed");
    }

    /// Committed files under a directory the file system now spells in another case, staged
    /// together under `Keep`: the shared directory is renamed back to the tree's case while it is
    /// pre-created, so the walk of each file has to start from that name and not from the one it
    /// was given. Only a case-sensitive file system can tell the two apart.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_of_a_committed_directory_two_targets_share() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let repository_id = RepositoryId::from(uuid::Uuid::now_v7());

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                let fixture =
                    test_repository_create(immutable_store, mutable_store, repository_id).await;
                if case_insensitive(&fixture.path) {
                    return;
                }
                let committed = fixture.path.join("Game").join("Fyre");
                std::fs::create_dir_all(&committed).expect("Create directory failed");
                for name in ["a.txt", "b.txt", "c.txt"] {
                    test_file_write(&committed.join(name), name.as_bytes());
                }
                test_commit_tree(&fixture, "Initial").await;

                let lowered = fixture.path.join("Game").join("fyre");
                std::fs::rename(&committed, &lowered).expect("rename to lowercase");
                test_file_write(&lowered.join("a.txt"), b"a changed");
                test_file_write(&lowered.join("b.txt"), b"b changed");

                let signature = file::stage::stage(
                    fixture.repository.clone(),
                    &fixture.write_token,
                    LoreArray::from_vec(vec![
                        LoreString::from(&lowered.join("a.txt")),
                        LoreString::from(&lowered.join("b.txt")),
                    ]),
                    StageOptions {
                        case_change: stage::StageCaseChange::Keep,
                        ..Default::default()
                    },
                )
                .await
                .expect("Failed to stage the case variation");

                assert_eq!(
                    vec!["Fyre".to_string()],
                    names_folding_to(&fixture.path.join("Game"), "fyre"),
                    "Keep puts the directory back in the tree's case"
                );

                let repository = fixture.repository.clone();
                let state = state::State::deserialize(repository.clone(), signature)
                    .await
                    .expect("Failed to deserialize the staged state");
                for (name, staged) in [("a.txt", true), ("b.txt", true), ("c.txt", false)] {
                    let node_link = state
                        .find_node_link(repository.clone(), &format!("Game/Fyre/{name}"))
                        .await
                        .expect("Failed to find the node");
                    let node = state
                        .node(repository.clone(), node_link.node)
                        .await
                        .expect("Failed to load the node");
                    assert_eq!(
                        (node.is_staged_modify(), node.is_staged_delete()),
                        (staged, false),
                        "{name} must be staged modified only where it was given"
                    );
                    assert_eq!(
                        state
                            .node_path(repository.clone(), node_link.node)
                            .await
                            .expect("Failed to read the node path"),
                        format!("Game/Fyre/{name}")
                    );
                }
            }))
            .await
            .expect("Test task failed");
    }

    /// The staged action of the node at `path`: `A`, `M`, `D`, or `-` where it is not staged.
    async fn staged_action(
        repository: &Arc<RepositoryContext>,
        state: &state::State,
        path: &str,
    ) -> &'static str {
        let node_link = state
            .find_node_link(repository.clone(), path)
            .await
            .expect("Failed to find the node");
        let node = state
            .node(repository.clone(), node_link.node)
            .await
            .expect("Failed to load the node");
        if node.is_staged_delete() {
            "D"
        } else if node.is_staged_add() {
            "A"
        } else if node.is_staged_modify() {
            "M"
        } else {
            "-"
        }
    }

    /// Files staged together under `Keep` below a directory the working tree holds under two
    /// spellings, the tree's and another, each file given under the spelling it stands under: the
    /// other spelling is merged into the tree's on disk, so every file is staged under the tree's
    /// spelling, a changed one as modified and a new one as added, forced or not. Only a
    /// case-sensitive file system holds the two side by side.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_of_targets_spelling_a_directory_two_ways() {
        for force in [true, false] {
            in_execution(async move {
                let (immutable_store, mutable_store, _) =
                    test_store_create().await.expect("Failed to create stores");
                let fixture = test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                )
                .await;
                if case_insensitive(&fixture.path) {
                    return;
                }
                let tracked = fixture
                    .path
                    .join("CaseRepro")
                    .join("Dir_Net")
                    .join("Meshes");
                std::fs::create_dir_all(tracked.join("Parts")).expect("Create directory failed");
                test_file_write(&tracked.join("A.txt"), b"a");
                test_file_write(&tracked.join("Parts").join("P.txt"), b"p");
                test_commit_tree(&fixture, "Initial").await;
                std::fs::remove_file(tracked.join("A.txt")).expect("remove A.txt");
                std::fs::remove_file(tracked.join("Parts").join("P.txt")).expect("remove P.txt");

                let other = fixture
                    .path
                    .join("CaseRepro")
                    .join("Dir_net")
                    .join("Meshes");
                std::fs::create_dir_all(other.join("Parts")).expect("Create directory failed");
                test_file_write(&tracked.join("B.txt"), b"b");
                test_file_write(&other.join("Parts").join("P.txt"), b"p changed");
                test_file_write(&other.join("Parts").join("C.txt"), b"c");
                test_file_write(&other.join("Unnamed.txt"), b"u");

                let stage = file::stage::stage(
                    fixture.repository.clone(),
                    &fixture.write_token,
                    LoreArray::from_vec(vec![
                        LoreString::from(&tracked.join("B.txt")),
                        LoreString::from(&other.join("Parts").join("P.txt")),
                        LoreString::from(&other.join("Parts").join("C.txt")),
                    ]),
                    StageOptions {
                        case_change: stage::StageCaseChange::Keep,
                        scan: true,
                        ..Default::default()
                    },
                );
                let signature = if force {
                    LORE_CONTEXT.scope(forced_execution(), stage).await
                } else {
                    stage.await
                }
                .expect("Failed to stage the two spellings");

                assert_eq!(
                    vec!["Dir_Net".to_string()],
                    names_folding_to(&fixture.path.join("CaseRepro"), "dir_net"),
                    "Keep merges the other spelling into the tree's, forced {force}"
                );
                for (name, content) in [
                    ("B.txt", &b"b"[..]),
                    ("Parts/P.txt", b"p changed"),
                    ("Parts/C.txt", b"c"),
                    ("Unnamed.txt", b"u"),
                ] {
                    assert_eq!(
                        std::fs::read(tracked.join(name)).ok().as_deref(),
                        Some(content),
                        "{name} under the tree's spelling, forced {force}"
                    );
                }

                let repository = fixture.repository.clone();
                let state = state::State::deserialize(repository.clone(), signature)
                    .await
                    .expect("Failed to deserialize the staged state");
                for (name, action) in [("B.txt", "A"), ("Parts/P.txt", "M"), ("Parts/C.txt", "A")] {
                    assert_eq!(
                        staged_action(
                            &repository,
                            &state,
                            &format!("CaseRepro/Dir_Net/Meshes/{name}")
                        )
                        .await,
                        action,
                        "{name}, forced {force}"
                    );
                }
            })
            .await;
        }
    }

    /// A file the working tree holds under both spellings of a directory with other content
    /// fails the stage under `Keep`, forced or not, and neither file is replaced.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_of_targets_spelling_a_directory_two_ways_replaces_no_file() {
        for force in [true, false] {
            in_execution(async move {
                let (immutable_store, mutable_store, _) =
                    test_store_create().await.expect("Failed to create stores");
                let fixture = test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                )
                .await;
                if case_insensitive(&fixture.path) {
                    return;
                }
                let tracked = fixture.path.join("Dir_Net");
                let other = fixture.path.join("Dir_net");
                std::fs::create_dir_all(&tracked).expect("Create directory failed");
                test_file_write(&tracked.join("A.txt"), b"a");
                test_commit_tree(&fixture, "Initial").await;
                std::fs::create_dir_all(&other).expect("Create directory failed");
                test_file_write(&tracked.join("B.txt"), b"b");
                test_file_write(&other.join("A.txt"), b"other");
                test_file_write(&other.join("C.txt"), b"c");

                let stage = file::stage::stage(
                    fixture.repository.clone(),
                    &fixture.write_token,
                    LoreArray::from_vec(vec![
                        LoreString::from(&tracked.join("B.txt")),
                        LoreString::from(&other.join("C.txt")),
                    ]),
                    StageOptions {
                        case_change: stage::StageCaseChange::Keep,
                        scan: true,
                        ..Default::default()
                    },
                );
                let staged = if force {
                    LORE_CONTEXT.scope(forced_execution(), stage).await
                } else {
                    stage.await
                };

                assert!(staged.is_err(), "the stage must fail, forced {force}");
                assert_eq!(
                    std::fs::read(tracked.join("A.txt")).ok().as_deref(),
                    Some(&b"a"[..]),
                    "the tree's spelling keeps its file, forced {force}"
                );
                assert_eq!(
                    std::fs::read(other.join("A.txt")).ok().as_deref(),
                    Some(&b"other"[..]),
                    "the other spelling keeps its file, forced {force}"
                );
            })
            .await;
        }
    }

    /// A tracked file staged under `Keep` by another spelling of its name, the working tree
    /// holding a file under each: with the same content the other spelling is dropped and the
    /// stage succeeds, and with other content the stage fails and both files keep theirs, forced
    /// or not.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_of_a_file_spelled_two_ways_replaces_no_file() {
        for (force, alike) in [(false, true), (true, true), (false, false), (true, false)] {
            in_execution(async move {
                let (immutable_store, mutable_store, _) =
                    test_store_create().await.expect("Failed to create stores");
                let fixture = test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                )
                .await;
                if case_insensitive(&fixture.path) {
                    return;
                }
                let tracked = fixture.path.join("Orange.txt");
                let other = fixture.path.join("orange.txt");
                test_file_write(&tracked, b"held");
                test_commit_tree(&fixture, "Initial").await;
                let incoming: &[u8] = if alike { b"held" } else { b"other" };
                test_file_write(&other, incoming);

                let stage = file::stage::stage(
                    fixture.repository.clone(),
                    &fixture.write_token,
                    LoreArray::from_vec(vec![LoreString::from(&other)]),
                    StageOptions {
                        case_change: stage::StageCaseChange::Keep,
                        ..Default::default()
                    },
                );
                let staged = if force {
                    LORE_CONTEXT.scope(forced_execution(), stage).await
                } else {
                    stage.await
                };

                assert_eq!(staged.is_ok(), alike, "forced {force}, alike {alike}");
                assert_eq!(
                    std::fs::read(&tracked).ok().as_deref(),
                    Some(&b"held"[..]),
                    "the tree's spelling keeps its file, forced {force}, alike {alike}"
                );
                assert_eq!(
                    std::fs::read(&other).ok(),
                    (!alike).then(|| incoming.to_vec()),
                    "the other spelling is dropped only where alike, forced {force}"
                );
            })
            .await;
        }
    }

    /// An execution of a dry run.
    fn dry_run_execution() -> Arc<ExecutionContext> {
        test_execution_with(LoreGlobalArgs {
            dry_run: 1,
            ..Default::default()
        })
    }

    /// A dry run staging under `Keep` moves nothing in the working tree and stages what the
    /// stage itself would: a changed file as modified and a new one as added, each under the
    /// tree's spelling. Covers a directory the working tree holds under another spelling than
    /// the tree's alone, staged by its files and by a walk from the root, and one it holds
    /// under both spellings. Only a case-sensitive file system spells the two apart.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_dry_run_stages_under_the_trees_spelling_and_moves_nothing() {
        for (both_spellings, from_root) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            in_execution(async move {
                let (immutable_store, mutable_store, _) =
                    test_store_create().await.expect("Failed to create stores");
                let fixture = test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                )
                .await;
                if case_insensitive(&fixture.path) {
                    return;
                }
                let layout = format!("both spellings {both_spellings}, from the root {from_root}");
                let tracked = fixture.path.join("Dir_Net");
                let other = fixture.path.join("Dir_net");
                std::fs::create_dir_all(tracked.join("Parts")).expect("Create directory failed");
                test_file_write(&tracked.join("A.txt"), b"a");
                test_file_write(&tracked.join("Parts").join("P.txt"), b"p");
                test_commit_tree(&fixture, "Initial").await;

                // Either the whole directory goes to the other spelling, or only the changed
                // file and the new one stand under it, beside the tree's.
                if both_spellings {
                    std::fs::remove_file(tracked.join("Parts").join("P.txt")).expect("remove P");
                    std::fs::create_dir_all(other.join("Parts")).expect("Create directory failed");
                } else {
                    std::fs::rename(&tracked, &other).expect("respell the directory");
                }
                test_file_write(&other.join("Parts").join("P.txt"), b"p changed");
                test_file_write(&other.join("Parts").join("C.txt"), b"c");

                let mut held_before = Vec::new();
                collect_filesystem(&fixture.path, "", &mut held_before);

                let targets = if from_root {
                    vec![LoreString::from(&fixture.path)]
                } else {
                    vec![
                        LoreString::from(&other.join("Parts").join("P.txt")),
                        LoreString::from(&other.join("Parts").join("C.txt")),
                    ]
                };
                let signature = LORE_CONTEXT
                    .scope(
                        dry_run_execution(),
                        file::stage::stage(
                            fixture.repository.clone(),
                            &fixture.write_token,
                            LoreArray::from_vec(targets),
                            StageOptions {
                                case_change: stage::StageCaseChange::Keep,
                                scan: true,
                                ..Default::default()
                            },
                        ),
                    )
                    .await
                    .expect("Failed to stage in a dry run");

                // The dry run moved, removed and wrote nothing.
                let mut held_after = Vec::new();
                collect_filesystem(&fixture.path, "", &mut held_after);
                assert_eq!(held_before, held_after, "{layout}");
                assert_eq!(
                    std::fs::read(other.join("Parts").join("P.txt"))
                        .ok()
                        .as_deref(),
                    Some(&b"p changed"[..]),
                    "{layout}"
                );

                // It staged each file as the stage would, under the tree's spelling.
                let repository = fixture.repository.clone();
                let state = state::State::deserialize(repository.clone(), signature)
                    .await
                    .expect("Failed to deserialize the staged state");
                for (name, action) in [("A.txt", "-"), ("Parts/P.txt", "M"), ("Parts/C.txt", "A")] {
                    assert_eq!(
                        staged_action(&repository, &state, &format!("Dir_Net/{name}")).await,
                        action,
                        "{name}, {layout}"
                    );
                }
            })
            .await;
        }
    }

    /// A directory staged under `Keep` by its own path, together with a new file given under
    /// another spelling of that directory, which the working tree holds beside it: the other
    /// spelling is merged into the directory and the file is staged below it as added. Covers the
    /// two at the root and below a directory itself spelled both ways, and a dry run, which stages
    /// the same and moves nothing. Only a case-sensitive file system holds the two side by side.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_of_a_directory_and_a_file_under_its_other_spelling() {
        for (nested, dry_run) in [(false, false), (true, false), (false, true), (true, true)] {
            in_execution(async move {
                let (immutable_store, mutable_store, _) =
                    test_store_create().await.expect("Failed to create stores");
                let fixture = test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                )
                .await;
                if case_insensitive(&fixture.path) {
                    return;
                }
                let layout = format!("nested {nested}, dry run {dry_run}");
                let (above, other_above, tree_above) = if nested {
                    (fixture.path.join("Top"), fixture.path.join("top"), "Top/")
                } else {
                    (fixture.path.clone(), fixture.path.clone(), "")
                };
                let tracked = above.join("Dir_Net");
                let other = other_above.join("Dir_net");
                std::fs::create_dir_all(&tracked).expect("Create directory failed");
                test_file_write(&tracked.join("A.txt"), b"a");
                test_commit_tree(&fixture, "Initial").await;
                std::fs::create_dir_all(&other).expect("Create directory failed");
                test_file_write(&tracked.join("A.txt"), b"a changed");
                test_file_write(&other.join("C.txt"), b"c");

                let mut held_before = Vec::new();
                collect_filesystem(&fixture.path, "", &mut held_before);

                let stage = file::stage::stage(
                    fixture.repository.clone(),
                    &fixture.write_token,
                    LoreArray::from_vec(vec![
                        LoreString::from(&tracked),
                        LoreString::from(&other.join("C.txt")),
                    ]),
                    StageOptions {
                        case_change: stage::StageCaseChange::Keep,
                        scan: true,
                        ..Default::default()
                    },
                );
                let signature = if dry_run {
                    LORE_CONTEXT.scope(dry_run_execution(), stage).await
                } else {
                    stage.await
                }
                .expect("Failed to stage the directory and the file");

                // The stage merges the other spelling away; the dry run leaves all as it was.
                let mut held_after = Vec::new();
                collect_filesystem(&fixture.path, "", &mut held_after);
                if dry_run {
                    assert_eq!(held_before, held_after, "{layout}");
                } else {
                    assert_eq!(
                        held_after,
                        [
                            format!("{tree_above}Dir_Net/A.txt"),
                            format!("{tree_above}Dir_Net/C.txt")
                        ],
                        "{layout}"
                    );
                }

                // Both files are staged under the tree's spelling.
                let repository = fixture.repository.clone();
                let state = state::State::deserialize(repository.clone(), signature)
                    .await
                    .expect("Failed to deserialize the staged state");
                for (name, action) in [("A.txt", "M"), ("C.txt", "A")] {
                    assert_eq!(
                        staged_action(&repository, &state, &format!("{tree_above}Dir_Net/{name}"))
                            .await,
                        action,
                        "{name}, {layout}"
                    );
                }
            })
            .await;
        }
    }

    /// A dry run staging under `Keep` fails where the stage itself would: a file the working
    /// tree holds with other content under both spellings of a directory, or of its own name.
    /// It leaves both files as they stand.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_dry_run_fails_where_a_file_would_be_replaced() {
        for in_directory in [true, false] {
            in_execution(async move {
                let (immutable_store, mutable_store, _) =
                    test_store_create().await.expect("Failed to create stores");
                let fixture = test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                )
                .await;
                if case_insensitive(&fixture.path) {
                    return;
                }
                // The same file under two spellings: of its directory, or of its own name.
                let (tracked, other, target) = if in_directory {
                    let other = fixture.path.join("Dir_net");
                    (
                        fixture.path.join("Dir_Net").join("A.txt"),
                        other.join("A.txt"),
                        other.join("C.txt"),
                    )
                } else {
                    let other = fixture.path.join("orange.txt");
                    (fixture.path.join("Orange.txt"), other.clone(), other)
                };
                std::fs::create_dir_all(tracked.parent().expect("parent"))
                    .expect("Create directory failed");
                test_file_write(&tracked, b"held");
                test_commit_tree(&fixture, "Initial").await;
                std::fs::create_dir_all(other.parent().expect("parent"))
                    .expect("Create directory failed");
                test_file_write(&other, b"other");
                test_file_write(&target, b"other");

                let staged = LORE_CONTEXT
                    .scope(
                        dry_run_execution(),
                        file::stage::stage(
                            fixture.repository.clone(),
                            &fixture.write_token,
                            LoreArray::from_vec(vec![LoreString::from(&target)]),
                            StageOptions {
                                case_change: stage::StageCaseChange::Keep,
                                scan: true,
                                ..Default::default()
                            },
                        ),
                    )
                    .await;

                // The dry run fails as the stage does, and neither file changed.
                assert!(staged.is_err(), "in a directory {in_directory}");
                assert_eq!(std::fs::read(&tracked).ok().as_deref(), Some(&b"held"[..]));
                assert_eq!(std::fs::read(&other).ok().as_deref(), Some(&b"other"[..]));
            })
            .await;
        }
    }

    /// A walk staging under `Keep` that lists a directory under both spellings fails where
    /// merging the two would replace a file with other content, as a stage and as a dry run, and
    /// both files keep theirs. Only a case-sensitive file system holds the two side by side.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_walk_fails_where_merging_two_spellings_would_replace_a_file() {
        for dry_run in [false, true] {
            in_execution(async move {
                let (immutable_store, mutable_store, _) =
                    test_store_create().await.expect("Failed to create stores");
                let fixture = test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                )
                .await;
                if case_insensitive(&fixture.path) {
                    return;
                }
                let tracked = fixture.path.join("Dir_Net");
                let other = fixture.path.join("Dir_net");
                std::fs::create_dir_all(&tracked).expect("Create directory failed");
                test_file_write(&tracked.join("A.txt"), b"held");
                test_commit_tree(&fixture, "Initial").await;
                std::fs::create_dir_all(&other).expect("Create directory failed");
                test_file_write(&other.join("A.txt"), b"other");

                // Staged from the root, so the walk meets both spellings in one listing.
                let stage = file::stage::stage(
                    fixture.repository.clone(),
                    &fixture.write_token,
                    LoreArray::from_vec(vec![LoreString::from(&fixture.path)]),
                    StageOptions {
                        case_change: stage::StageCaseChange::Keep,
                        scan: true,
                        ..Default::default()
                    },
                );
                let staged = if dry_run {
                    LORE_CONTEXT.scope(dry_run_execution(), stage).await
                } else {
                    stage.await
                };

                assert!(staged.is_err(), "the stage must fail, dry run {dry_run}");
                assert_eq!(
                    std::fs::read(tracked.join("A.txt")).ok().as_deref(),
                    Some(&b"held"[..]),
                    "dry run {dry_run}"
                );
                assert_eq!(
                    std::fs::read(other.join("A.txt")).ok().as_deref(),
                    Some(&b"other"[..]),
                    "dry run {dry_run}"
                );
            })
            .await;
        }
    }

    /// What a staging left behind: whether it succeeded, the names the file
    /// system holds, and the names the tree holds.
    #[derive(Debug, PartialEq, Eq)]
    struct CaseOutcome {
        staged: bool,
        filesystem: Vec<String>,
        tree: Vec<String>,
    }

    fn collect_filesystem(root: &std::path::Path, prefix: &str, into: &mut Vec<String>) {
        let mut entries: Vec<_> = std::fs::read_dir(root)
            .expect("read dir")
            .map(|entry| entry.expect("entry"))
            .collect();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == ".lore" {
                continue;
            }
            let path = format!("{prefix}{name}");
            if entry.path().is_dir() {
                collect_filesystem(&entry.path(), &format!("{path}/"), into);
            } else {
                into.push(path);
            }
        }
    }

    async fn collect_tree(
        repository: Arc<RepositoryContext>,
        state: &state::State,
        node: node::NodeID,
        prefix: &str,
        into: &mut Vec<String>,
    ) {
        let block_index = node::NodeBlock::index(node);
        let block = state
            .block(repository.clone(), block_index)
            .await
            .expect("read block");
        block
            .deserialize_nametable_for_tests(repository.clone())
            .await
            .expect("read name table");
        let index = node::Node::index(node);
        let name = block.node_name_clone(node).expect("read node name");
        let path = format!("{prefix}{name}");
        let entry = block.node(index);
        if entry.is_directory() {
            if let Some(child) = entry.child() {
                Box::pin(collect_tree(
                    repository.clone(),
                    state,
                    child,
                    &format!("{path}/"),
                    into,
                ))
                .await;
            }
        } else {
            into.push(path);
        }
        if let Some(sibling) = entry.sibling() {
            Box::pin(collect_tree(repository, state, sibling, prefix, into)).await;
        }
    }

    /// [`stage_case_scenario_with_scan`], taking `given` as the paths to stage
    /// rather than walking the directory listing.
    async fn stage_case_scenario(
        initial: &[&str],
        on_disk: &[&str],
        given: &[&str],
        case_change: stage::StageCaseChange,
    ) -> CaseOutcome {
        stage_case_scenario_with_scan(initial, on_disk, given, case_change, false).await
    }

    /// Stage `initial` so the tree holds those names, put the file system into
    /// `on_disk`, and stage `given` under `case_change`, walking the directory
    /// listing where `scan` is set and taking the paths as given otherwise.
    ///
    /// The file system is rebuilt rather than renamed into place: on Windows,
    /// writing to a path that differs from an existing one only by case reuses
    /// the name already stored, so the only way to be sure of the case on disk
    /// is to delete what is there and create it afresh.
    async fn stage_case_scenario_with_scan(
        initial: &[&str],
        on_disk: &[&str],
        given: &[&str],
        case_change: stage::StageCaseChange,
        scan: bool,
    ) -> CaseOutcome {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let repository_id = RepositoryId::from(uuid::Uuid::now_v7());
        let initial: Vec<String> = initial.iter().map(|it| (*it).to_string()).collect();
        let on_disk: Vec<String> = on_disk.iter().map(|it| (*it).to_string()).collect();
        let given: Vec<String> = given.iter().map(|it| (*it).to_string()).collect();

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                let tempdir = generate_tempdir();
                let path = tempdir.to_path_buf();
                std::fs::create_dir_all(path.as_path()).expect("Create directory failed");
                let default_branch_id = Context::from(uuid::Uuid::now_v7());
                let write_token = repository::RepositoryWriteToken::acquire(path.as_path()).await;
                let created_repo = repository::create_local(
                    path.as_path(),
                    &write_token,
                    repository_id,
                    default_branch_id,
                    branch::DEFAULT_DEFAULT_NAME.to_string(),
                    repository::RepositoryConfig::default(),
                    false,
                )
                .await
                .expect("Failed to initialize repository");

                let repository = Arc::new(
                    RepositoryContext::new(
                        default_repository_creation_args(
                            immutable_store.clone(),
                            mutable_store.clone(),
                        )
                        .with_path(&path)
                        .with_id(repository_id)
                        .with_instance_id(created_repo.instance_id),
                    )
                    .with_write_token(write_token.share()),
                );
                lore_revision::instance::store_current_anchor_branch(
                    &repository,
                    default_branch_id,
                )
                .await
                .expect("Failed to store anchor branch");

                let write_files = |names: &[String]| {
                    for name in names {
                        let file = path.as_path().join(name);
                        std::fs::create_dir_all(file.parent().expect("has a parent"))
                            .expect("create parent");
                        let mut handle = std::fs::File::options()
                            .create(true)
                            .truncate(true)
                            .write(true)
                            .open(file.as_path())
                            .expect("create file");
                        handle.write_all(&[0, 1, 2]).expect("write file");
                    }
                };

                write_files(&initial);
                file::stage::stage(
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
                .expect("Failed to stage the initial tree");

                // Delete before creating, so the case on disk is the one asked
                // for rather than the one already recorded.
                for entry in std::fs::read_dir(path.as_path()).expect("read root") {
                    let entry = entry.expect("entry");
                    if entry.file_name() == ".lore" {
                        continue;
                    }
                    if entry.path().is_dir() {
                        std::fs::remove_dir_all(entry.path()).expect("remove dir");
                    } else {
                        std::fs::remove_file(entry.path()).expect("remove file");
                    }
                }
                write_files(&on_disk);

                let targets: Vec<LoreString> = given
                    .iter()
                    .map(|name| LoreString::from(&path.as_path().join(name)))
                    .collect();
                let staged = file::stage::stage(
                    repository.clone(),
                    &write_token,
                    LoreArray::from_vec(targets),
                    StageOptions {
                        case_change,
                        node_flags: NodeFlags::NoFlags,
                        file_id: None,
                        no_children: false,
                        scan,
                    },
                )
                .await;

                let mut filesystem = Vec::new();
                collect_filesystem(path.as_path(), "", &mut filesystem);

                let mut tree = Vec::new();
                if let Ok(signature) = staged.as_ref() {
                    let state = state::State::deserialize(repository.clone(), *signature)
                        .await
                        .expect("Failed to deserialize the staged state");
                    let root = state
                        .block(repository.clone(), 0)
                        .await
                        .expect("Failed to read the root block");
                    if let Some(child) = root.node(0).child() {
                        collect_tree(repository.clone(), &state, child, "", &mut tree).await;
                    }
                    tree.sort();
                }

                CaseOutcome {
                    staged: staged.is_ok(),
                    filesystem,
                    tree,
                }
            }))
            .await
            .expect("Test task failed")
    }

    const LEAF_TREE: &[&str] = &["Assets/Rock.mesh"];
    const SHARED_TREE: &[&str] = &["Assets/first.file", "Assets/second.file"];

    fn shared(directory: &str) -> Vec<String> {
        vec![
            format!("{directory}/first.file"),
            format!("{directory}/second.file"),
        ]
    }

    /// A component has three names - the path as given, the name the file
    /// system holds, and the name the node holds - and staging has to reconcile
    /// them however they disagree. `Error` refuses when the file system and the
    /// tree disagree, and is untroubled by the caller having typed a third
    /// case variation, since resolving the given path against the file system settles
    /// that before the node is ever consulted.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_case_error_mode() {
        let mode = stage::StageCaseChange::Error;

        // Given differs, file system and node agree: nothing has changed.
        let outcome = stage_case_scenario(LEAF_TREE, LEAF_TREE, &["Assets/ROCK.MESH"], mode).await;
        assert!(outcome.staged, "a differently typed path is not a change");
        assert_eq!(outcome.filesystem, vec!["Assets/Rock.mesh".to_string()]);
        assert_eq!(outcome.tree, vec!["Assets/Rock.mesh".to_string()]);

        for (label, on_disk, given) in [
            // Given follows the file system, which the node disagrees with.
            (
                "given follows the file system",
                "Assets/rock.MESH",
                "Assets/rock.MESH",
            ),
            // Given follows the node, which the file system disagrees with.
            (
                "given follows the node",
                "Assets/rock.MESH",
                "Assets/Rock.mesh",
            ),
            // Given is a third case variation of its own.
            ("all three differ", "Assets/rock.MESH", "Assets/ROCK.mesh"),
        ] {
            let outcome = stage_case_scenario(LEAF_TREE, &[on_disk], &[given], mode).await;
            assert!(!outcome.staged, "{label}: the case change must be refused");
            assert_eq!(
                outcome.filesystem,
                vec![on_disk.to_string()],
                "{label}: a refused stage must leave the file system alone"
            );
        }
    }

    /// `Error` leaves two names in one directory differing only in case to the
    /// walk, so the second entry finds the child the first one claimed already
    /// taken and only the search behind it reaches the node, which is what
    /// reports the mismatch.
    ///
    /// A case insensitive file system holds one of the two names, leaving
    /// nothing to collide and the stage to stand. That is asserted rather than
    /// skipped, so the test cannot pass without having tested anything.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_case_of_two_variations_in_one_directory() {
        let outcome = stage_case_scenario_with_scan(
            LEAF_TREE,
            &["Assets/Rock.mesh", "Assets/rock.mesh"],
            &["Assets"],
            stage::StageCaseChange::Error,
            true,
        )
        .await;

        let both_variations_on_disk = outcome.filesystem.len() == 2;
        assert_eq!(
            outcome.staged, !both_variations_on_disk,
            "a directory holding both case variations must be refused and one holding a single name must not, fs={:?} tree={:?}",
            outcome.filesystem, outcome.tree
        );
    }

    /// Two names differing only in case that the tree holds neither of: the
    /// first stages as a new child, and the second has to find the child the
    /// first one linked in, which is ahead of the listing the walk holds.
    ///
    /// Whichever of the two the walk reaches first creates it, so the second is
    /// refused either way, unlike a scenario where the tree already holds one of
    /// the names and the order decides which entry the mismatch falls to.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_case_of_two_variations_neither_already_in_the_tree() {
        let outcome = stage_case_scenario_with_scan(
            &["Assets/other.file"],
            &["Assets/other.file", "Assets/Rock.mesh", "Assets/rock.mesh"],
            &["Assets"],
            stage::StageCaseChange::Error,
            true,
        )
        .await;

        let both_variations_on_disk = outcome.filesystem.len() == 3;
        assert_eq!(
            outcome.staged, !both_variations_on_disk,
            "the second of two case variations must find the child the first one added, \
             fs={:?} tree={:?}",
            outcome.filesystem, outcome.tree
        );
    }

    /// `Keep` treats the difference as unintended and puts the file system back
    /// to what the tree holds, leaving the tree as it was.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_case_keep_mode() {
        let mode = stage::StageCaseChange::Keep;

        for (label, on_disk, given) in [
            (
                "given follows the file system",
                "Assets/rock.MESH",
                "Assets/rock.MESH",
            ),
            (
                "given follows the node",
                "Assets/rock.MESH",
                "Assets/Rock.mesh",
            ),
            ("all three differ", "Assets/rock.MESH", "Assets/ROCK.mesh"),
            (
                "only the given path differs",
                "Assets/Rock.mesh",
                "Assets/ROCK.MESH",
            ),
        ] {
            let outcome = stage_case_scenario(LEAF_TREE, &[on_disk], &[given], mode).await;
            assert!(outcome.staged, "{label}: staging must succeed");
            assert_eq!(
                outcome.filesystem,
                vec!["Assets/Rock.mesh".to_string()],
                "{label}: the file system must be put back to what the tree holds"
            );
            assert_eq!(
                outcome.tree,
                vec!["Assets/Rock.mesh".to_string()],
                "{label}: the tree keeps the name it had"
            );
        }
    }

    /// `Rename` treats the difference as intended and updates the tree to what
    /// the file system holds, leaving the file system as it is.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_case_rename_mode() {
        let mode = stage::StageCaseChange::Rename;

        for (label, on_disk, given) in [
            (
                "given follows the file system",
                "Assets/rock.MESH",
                "Assets/rock.MESH",
            ),
            (
                "given follows the node",
                "Assets/rock.MESH",
                "Assets/Rock.mesh",
            ),
            ("all three differ", "Assets/rock.MESH", "Assets/ROCK.mesh"),
        ] {
            let outcome = stage_case_scenario(LEAF_TREE, &[on_disk], &[given], mode).await;
            assert!(outcome.staged, "{label}: staging must succeed");
            assert_eq!(
                outcome.filesystem,
                vec![on_disk.to_string()],
                "{label}: the file system keeps the name it has"
            );
            assert_eq!(
                outcome.tree,
                vec![on_disk.to_string()],
                "{label}: the tree must take the name the file system holds"
            );
        }

        // Nothing to rename: the caller simply typed it differently.
        let outcome = stage_case_scenario(LEAF_TREE, LEAF_TREE, &["Assets/ROCK.MESH"], mode).await;
        assert!(outcome.staged);
        assert_eq!(outcome.filesystem, vec!["Assets/Rock.mesh".to_string()]);
        assert_eq!(outcome.tree, vec!["Assets/Rock.mesh".to_string()]);
    }

    /// The same three-way disagreement, on a directory two targets share - which
    /// is the shape that has a prefix to resolve once for both of them, and so
    /// the one where an answer carried between them could be the wrong one.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_case_of_a_shared_directory() {
        // Given differs, file system and node agree.
        let given: Vec<&str> = vec!["ASSETS/first.file", "ASSETS/second.file"];
        let outcome = stage_case_scenario(
            SHARED_TREE,
            SHARED_TREE,
            &given,
            stage::StageCaseChange::Error,
        )
        .await;
        assert!(
            outcome.staged,
            "a differently typed directory is not a change"
        );
        assert_eq!(outcome.filesystem, shared("Assets"));
        assert_eq!(outcome.tree, shared("Assets"));

        // The file system disagrees with the node about the directory, and the
        // targets are given in each of the three case variations in turn.
        let lowered = shared("assets");
        let lowered: Vec<&str> = lowered.iter().map(String::as_str).collect();
        for given in [&lowered, &vec!["Assets/first.file", "Assets/second.file"]] {
            let outcome =
                stage_case_scenario(SHARED_TREE, &lowered, given, stage::StageCaseChange::Error)
                    .await;
            assert!(!outcome.staged, "the case change must be refused");
            assert_eq!(outcome.filesystem, shared("assets"));

            let outcome =
                stage_case_scenario(SHARED_TREE, &lowered, given, stage::StageCaseChange::Keep)
                    .await;
            assert!(outcome.staged);
            assert_eq!(
                outcome.filesystem,
                shared("Assets"),
                "Keep puts the directory back to what the tree holds"
            );
            assert_eq!(outcome.tree, shared("Assets"));

            let outcome =
                stage_case_scenario(SHARED_TREE, &lowered, given, stage::StageCaseChange::Rename)
                    .await;
            assert!(outcome.staged);
            assert_eq!(
                outcome.filesystem,
                shared("assets"),
                "Rename leaves the directory as the file system has it"
            );
            assert_eq!(outcome.tree, shared("assets"));
        }
    }

    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_move() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let repository_id = RepositoryId::from(uuid::Uuid::now_v7());

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                let tempdir = generate_tempdir();
                let path = tempdir.to_path_buf();
                std::fs::create_dir_all(path.as_path()).expect("Create directory failed");
                let default_branch_id = Context::from(uuid::Uuid::now_v7());
                let write_token = repository::RepositoryWriteToken::acquire(path.as_path()).await;
                let created_repo = repository::create_local(
                    path.as_path(),
                    &write_token,
                    repository_id,
                    default_branch_id,
                    branch::DEFAULT_DEFAULT_NAME.to_string(),
                    repository::RepositoryConfig::default(),
                    false,
                )
                .await
                .expect("Failed to initialize repository");

                let repository = Arc::new(
                    RepositoryContext::new(
                        default_repository_creation_args(
                            immutable_store.clone(),
                            mutable_store.clone(),
                        )
                        .with_path(&path)
                        .with_id(repository_id)
                        .with_instance_id(created_repo.instance_id),
                    )
                    .with_write_token(write_token.share()),
                );

                lore_revision::instance::store_current_anchor_branch(
                    &repository,
                    default_branch_id,
                )
                .await
                .expect("Failed to store anchor branch");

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

                let _ = file::stage::stage(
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

                // Commit the initial state
                let options = CommitOptions {
                    message: String::new(),
                    link_messages: std::collections::HashMap::new(),
                    link: None,
                    layer_messages: std::collections::HashMap::new(),
                    layer: None,
                };
                let signature = commit::commit_boxed(repository.clone(), &write_token, options)
                    .await
                    .expect("Failed to commit");

                // Load the initial state and verify it has one node
                let state = state::State::deserialize(repository.clone(), signature)
                    .await
                    .expect("Failed to deserialize initial staged state");
                let tree = state
                    .tree(repository.clone())
                    .await
                    .expect("Failed to deserialize tree");
                assert_eq!(tree.block_count, 1);

                let block = state
                    .block(repository.clone(), 0)
                    .await
                    .expect("Failed to deserialize block");
                assert!(block.node(0).child().is_some());

                let node_id = block.node(0).child().unwrap();

                let node = state
                    .node(repository.clone(), node_id)
                    .await
                    .expect("Failed to get staged node");

                let file_id = node.address.context;

                std::fs::remove_file(file_path.as_path()).expect("Failed to remove test file");

                // Create test file that differs in a different path
                let other_path = path.join("someDir");
                std::fs::create_dir_all(other_path.as_path()).expect("Failed to create directory");
                let other_file_path = other_path.as_path().join("Some.file");
                {
                    let mut file = std::fs::File::options()
                        .create(true)
                        .truncate(true)
                        .read(true)
                        .write(true)
                        .open(other_file_path.as_path())
                        .expect("Failed to create test file");
                    file.write_all(&[0, 1, 2, 3, 4, 5])
                        .expect("Failed to write test file");
                }

                lore_debug!("Staging bad move, expecting failure",);
                let bad_file_path = other_path.as_path().join("bad.file");
                let _ = file::stage::stage_move(
                    repository.clone(),
                    &write_token,
                    file_path.to_string_lossy().to_string(),
                    bad_file_path.to_string_lossy().to_string(),
                    StageOptions {
                        case_change: stage::StageCaseChange::Rename,
                        node_flags: NodeFlags::NoFlags,
                        file_id: None,
                        no_children: false,
                        scan: true,
                    },
                )
                .await
                .expect_err("Stage moved to non-existing target file did not fail as expected");

                lore_debug!("Staging good move, expecting success");
                let signature = file::stage::stage_move(
                    repository.clone(),
                    &write_token,
                    file_path.to_string_lossy().to_string(),
                    other_file_path.to_string_lossy().to_string(),
                    StageOptions {
                        case_change: stage::StageCaseChange::Rename,
                        node_flags: NodeFlags::NoFlags,
                        file_id: None,
                        no_children: false,
                        scan: true,
                    },
                )
                .await
                .expect("Stage moved file failed");

                // Verify the state was updated as expected
                lore_debug!("Verify updated state");
                let state = state::State::deserialize(repository.clone(), signature)
                    .await
                    .expect("Failed to deserialize staged state");

                let node_link = state
                    .find_node_link(repository.clone(), "someDir/Some.file")
                    .await
                    .expect("Failed to find staged node");

                let node = state
                    .node(repository.clone(), node_link.node)
                    .await
                    .expect("Failed to load staged node");

                assert!(
                    node.is_staged_move(),
                    "Node is not staged moved as expected"
                );

                // Commit the updated state
                lore_debug!("Commit updated state");
                let options = CommitOptions {
                    message: String::new(),
                    link_messages: std::collections::HashMap::new(),
                    link: None,
                    layer_messages: std::collections::HashMap::new(),
                    layer: None,
                };
                let signature = commit::commit_boxed(repository.clone(), &write_token, options)
                    .await
                    .expect("Failed to commit");

                // Verify the committed state
                lore_debug!("Verify committed state");
                let state = state::State::deserialize(repository.clone(), signature)
                    .await
                    .expect("Failed to deserialize committed state");

                // Verify the node and file ID was maintained
                lore_debug!("Verify node and file ID was maintained");
                let node_link = state
                    .find_node_link(repository.clone(), "someDir/Some.file")
                    .await
                    .expect("Failed to find staged node");

                assert_eq!(node_link.node, node_id);

                let node = state
                    .node(repository.clone(), node_link.node)
                    .await
                    .expect("Failed to get child node");

                assert_eq!(node.address.context, file_id);
            }))
            .await
            .expect("Test task failed");
    }

    /// How the targets given to one `stage` call are handed to it.
    enum TargetDelivery {
        /// Every target in one call, which resolves them concurrently and
        /// collects them in completion order.
        Together,
        /// One target per call, which leaves a single resolution in flight and
        /// so cannot reorder anything.
        OneAtATime,
    }

    /// Every file node reachable from the root as `path size flags`, sorted, as
    /// the tree the staging arrived at.
    ///
    /// Size and flags are what make this an assertion rather than a listing: the
    /// seed commit already put every path in the tree, so a staging that reached
    /// fewer targets than it should still names them all, and only the edit it
    /// failed to take up tells the two apart.
    async fn staged_file_listing(
        repository: Arc<RepositoryContext>,
        state: Arc<state::State>,
    ) -> Vec<String> {
        let mut found = Vec::new();
        let mut stack = vec![(node::ROOT_NODE, String::new())];
        while let Some((parent, prefix)) = stack.pop() {
            let children = state
                .node_children(repository.clone(), parent)
                .await
                .expect("Failed to read children");
            for child in children {
                let name = state
                    .node_name_clone(repository.clone(), child)
                    .await
                    .expect("Failed to read a node name");
                let path = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}/{name}")
                };
                let node = state
                    .node(repository.clone(), child)
                    .await
                    .expect("Failed to read a node");
                if node.is_directory() {
                    stack.push((child, path));
                } else {
                    found.push(format!("{path} {} {:#x}", node.size, node.flags));
                }
            }
        }
        found.sort();
        found
    }

    /// Seed a repository, commit it, dirty an edit under each target, then stage
    /// the targets the given way and return the tree it produced.
    ///
    /// The targets are three directories and a loose file, so one list covers
    /// both resolution results: a directory resolves to its dirty descendants,
    /// the file resolves to itself.
    async fn stage_targets_and_list(
        immutable_store: Arc<dyn lore_storage::immutable_store::ImmutableStore>,
        mutable_store: Arc<dyn lore_storage::mutable_store::MutableStore>,
        delivery: TargetDelivery,
    ) -> Vec<String> {
        let repository_id = RepositoryId::from(uuid::Uuid::now_v7());
        let tempdir = generate_tempdir();
        let path = tempdir.to_path_buf();
        std::fs::create_dir_all(path.as_path()).expect("Create directory failed");
        let default_branch_id = Context::from(uuid::Uuid::now_v7());
        let write_token = repository::RepositoryWriteToken::acquire(path.as_path()).await;
        let created_repo = repository::create_local(
            path.as_path(),
            &write_token,
            repository_id,
            default_branch_id,
            branch::DEFAULT_DEFAULT_NAME.to_string(),
            repository::RepositoryConfig::default(),
            false,
        )
        .await
        .expect("Failed to initialize repository");

        let repository = Arc::new(
            RepositoryContext::new(
                default_repository_creation_args(immutable_store, mutable_store)
                    .with_path(&path)
                    .with_id(repository_id)
                    .with_instance_id(created_repo.instance_id),
            )
            .with_write_token(write_token.share()),
        );

        lore_revision::instance::store_current_anchor_branch(&repository, default_branch_id)
            .await
            .expect("Failed to store anchor branch");

        let directories = ["alpha", "beta", "gamma"];
        for directory in directories {
            std::fs::create_dir(path.as_path().join(directory)).expect("Create directory failed");
            for name in ["one.file", "two.file"] {
                let mut file = std::fs::File::create(path.as_path().join(directory).join(name))
                    .expect("Failed to create test file");
                file.write_all(b"seed").expect("Failed to write test file");
            }
        }
        let mut loose =
            std::fs::File::create(path.as_path().join("root.file")).expect("Failed to create");
        loose.write_all(b"seed").expect("Failed to write");

        let scan_options = StageOptions {
            case_change: stage::StageCaseChange::Error,
            node_flags: NodeFlags::NoFlags,
            file_id: None,
            no_children: false,
            scan: true,
        };
        Box::pin(file::stage::stage(
            repository.clone(),
            &write_token,
            LoreArray::from_vec(vec![LoreString::from(&path)]),
            scan_options,
        ))
        .await
        .expect("Failed to stage the seed tree");
        commit::commit_boxed(
            repository.clone(),
            &write_token,
            CommitOptions {
                message: String::new(),
                link_messages: std::collections::HashMap::new(),
                link: None,
                layer_messages: std::collections::HashMap::new(),
                layer: None,
            },
        )
        .await
        .expect("Failed to commit the seed tree");

        let mut edited = Vec::new();
        for directory in directories {
            let edit = path.as_path().join(directory).join("one.file");
            let mut file = std::fs::File::create(edit.as_path()).expect("Failed to reopen");
            file.write_all(b"edited").expect("Failed to write");
            edited.push(LoreString::from(&edit));
        }
        let loose_edit = path.as_path().join("root.file");
        let mut file = std::fs::File::create(loose_edit.as_path()).expect("Failed to reopen");
        file.write_all(b"edited").expect("Failed to write");
        edited.push(LoreString::from(&loose_edit));

        file::dirty::dirty(repository.clone(), LoreArray::from_vec(edited))
            .await
            .expect("Failed to mark the edits dirty");

        let mut targets: Vec<LoreString> = directories
            .iter()
            .map(|directory| LoreString::from(&path.as_path().join(directory)))
            .collect();
        targets.push(LoreString::from(&loose_edit));

        let stage_options = StageOptions {
            case_change: stage::StageCaseChange::Error,
            node_flags: NodeFlags::NoFlags,
            file_id: None,
            no_children: false,
            scan: false,
        };
        let signature = match delivery {
            TargetDelivery::Together => Box::pin(file::stage::stage(
                repository.clone(),
                &write_token,
                LoreArray::from_vec(targets),
                stage_options,
            ))
            .await
            .expect("Failed to stage the targets together"),
            TargetDelivery::OneAtATime => {
                let mut last = None;
                for target in targets {
                    last = Some(
                        Box::pin(file::stage::stage(
                            repository.clone(),
                            &write_token,
                            LoreArray::from_vec(vec![target]),
                            stage_options,
                        ))
                        .await
                        .expect("Failed to stage a target"),
                    );
                }
                last.expect("No target was staged")
            }
        };

        let staged = state::State::deserialize(repository.clone(), signature)
            .await
            .expect("Failed to deserialize the staged state");
        staged_file_listing(repository.clone(), staged).await
    }

    /// A repository with one file committed on a branch whose metadata `status` reads, a context
    /// over it reading through an [`HoldingFilesystem`], that filesystem, and the revision
    /// committed.
    async fn exact_fixture(
        immutable_store: Arc<dyn lore_storage::immutable_store::ImmutableStore>,
        mutable_store: Arc<dyn lore_storage::mutable_store::MutableStore>,
    ) -> (
        TestRepository,
        Arc<RepositoryContext>,
        Arc<HoldingFilesystem>,
        Hash,
    ) {
        let instance = test_repository_create(
            immutable_store,
            mutable_store,
            RepositoryId::from(uuid::Uuid::now_v7()),
        )
        .await;
        let (_, branch_id) = instance::load_current_anchor_boxed(&instance.repository)
            .await
            .expect("Failed to load the anchor");
        branch::create(
            instance.repository.clone(),
            &instance.write_token,
            branch_id,
            branch::DEFAULT_DEFAULT_NAME,
            branch::default_category(),
            "test-user",
            0,
            vec![],
            false,
            false,
        )
        .await
        .expect("Failed to create the branch metadata");
        test_file_write(&instance.path.join("seed.txt"), b"seed");
        let committed = test_commit_tree(&instance, "Seed").await.revision();
        let (exact, filesystem) = test_holding_context(&instance.repository);
        (instance, exact, filesystem, committed)
    }

    /// Stages the root of `instance` through `repository`, trusting dirty flags.
    async fn stage_root(instance: &TestRepository, repository: Arc<RepositoryContext>) -> Hash {
        file::stage::stage(
            repository,
            &instance.write_token,
            LoreArray::from_vec(vec![LoreString::from(&instance.path)]),
            StageOptions::default(),
        )
        .await
        .expect("Stage failed")
    }

    /// Over a provider that holds its state, whose diff is exact, a directory stage stages what the
    /// diff finds with nothing marked before it, reading the marks and the content through one
    /// operation. Over the OS provider the same stage trusts the dirty flags and stages nothing.
    #[tokio::test]
    async fn a_directory_stage_over_an_exact_diff_stages_what_nothing_marked() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let (instance, exact, filesystem, committed) =
                    exact_fixture(immutable_store, mutable_store).await;
                test_file_write(&instance.path.join("added.txt"), b"added");

                let trusting = stage_root(&instance, instance.repository.clone()).await;
                assert_eq!(trusting, committed, "the fixture staged an unmarked file");

                let staged = stage_root(&instance, exact.clone()).await;
                assert_eq!(
                    filesystem.begins.load(std::sync::atomic::Ordering::Acquire),
                    1,
                    "the stage marked and staged through more than one operation"
                );
                let state = state::State::deserialize(exact.clone(), staged)
                    .await
                    .expect("Failed to deserialize the staged state");
                let listing = staged_file_listing(exact, state).await;
                assert!(
                    listing.iter().any(|file| file.starts_with("added.txt ")),
                    "the stage left out the file the exact diff finds: {listing:?}"
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// A stage over an exact diff discards an add the working tree no longer holds, and with
    /// nothing else staged leaves no staged state.
    #[tokio::test]
    async fn a_stage_over_an_exact_diff_discards_a_reverted_add() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let (instance, exact, _, committed) =
                    exact_fixture(immutable_store, mutable_store).await;
                let added = instance.path.join("added.txt");
                test_file_write(&added, b"added");
                file::dirty::dirty(
                    instance.repository.clone(),
                    LoreArray::from_vec(vec![LoreString::from(&added)]),
                )
                .await
                .expect("Dirty failed");
                std::fs::remove_file(&added).expect("Remove failed");

                let staged = stage_root(&instance, exact.clone()).await;
                let (_, held, _) = state::State::deserialize_current_and_staged(exact)
                    .await
                    .expect("Failed to deserialize the states");
                assert_eq!(staged, committed);
                assert!(
                    held.is_none(),
                    "the staged state still holds the reverted add"
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// A stage of several targets over an exact diff marks below each, the walks running side by
    /// side, and discards what any of them finds stale once all have drained.
    #[tokio::test]
    async fn a_stage_of_several_targets_over_an_exact_diff_marks_below_each() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let (instance, exact, _, _) = exact_fixture(immutable_store, mutable_store).await;
                for directory in ["a", "b"] {
                    let directory = instance.path.join(directory);
                    std::fs::create_dir_all(&directory).expect("Create failed");
                    test_file_write(&directory.join("seed.txt"), b"seed");
                }
                test_commit_tree(&instance, "Directories").await;
                test_file_write(&instance.path.join("a/added.txt"), b"added");
                test_file_write(&instance.path.join("b/added.txt"), b"added");
                let gone = instance.path.join("b/gone.txt");
                test_file_write(&gone, b"gone");
                file::dirty::dirty(
                    instance.repository.clone(),
                    LoreArray::from_vec(vec![LoreString::from(&gone)]),
                )
                .await
                .expect("Dirty failed");
                std::fs::remove_file(&gone).expect("Remove failed");

                let staged = file::stage::stage(
                    exact.clone(),
                    &instance.write_token,
                    LoreArray::from_vec(vec![
                        LoreString::from(&instance.path.join("a")),
                        LoreString::from(&instance.path.join("b")),
                    ]),
                    StageOptions::default(),
                )
                .await
                .expect("Stage failed");
                let state = state::State::deserialize(exact.clone(), staged)
                    .await
                    .expect("Failed to deserialize the staged state");
                let listing = staged_file_listing(exact, state).await;
                for added in ["a/added.txt ", "b/added.txt "] {
                    assert!(
                        listing.iter().any(|file| file.starts_with(added)),
                        "the stage left out {added}found below a target: {listing:?}"
                    );
                }
                assert!(
                    !listing.iter().any(|file| file.starts_with("b/gone.txt ")),
                    "the staged state still holds the reverted add: {listing:?}"
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// A stage over an exact diff marks the paths it is given in parallel, and the walk below an
    /// untracked path creates the directory nodes the tree lacks above it. Many new files sharing
    /// new directories must still leave each directory as one node, holding each file once.
    #[tokio::test]
    async fn a_stage_of_new_files_over_an_exact_diff_creates_each_shared_new_directory_once() {
        const FILES: usize = 64;
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let (instance, exact, _, _) = exact_fixture(immutable_store, mutable_store).await;
                let mut paths = Vec::new();
                for directory in ["fresh/one", "fresh/two"] {
                    std::fs::create_dir_all(instance.path.join(directory))
                        .expect("Create directory failed");
                    for index in 0..FILES {
                        let path = instance.path.join(format!("{directory}/{index:03}.txt"));
                        test_file_write(&path, b"new");
                        paths.push(LoreString::from(&path));
                    }
                }

                let staged = file::stage::stage(
                    exact.clone(),
                    &instance.write_token,
                    LoreArray::from_vec(paths),
                    StageOptions::default(),
                )
                .await
                .expect("Stage failed");
                let staged = state::State::deserialize(exact.clone(), staged)
                    .await
                    .expect("Failed to deserialize the staged state");

                let fresh = children_named(&exact, &staged, node::ROOT_NODE, "fresh").await;
                assert_eq!(fresh.len(), 1, "one node for the shared directory");
                for directory in ["one", "two"] {
                    let nodes = children_named(&exact, &staged, fresh[0], directory).await;
                    assert_eq!(nodes.len(), 1, "one node for fresh/{directory}");
                    for index in 0..FILES {
                        let name = format!("{index:03}.txt");
                        let files = children_named(&exact, &staged, nodes[0], &name).await;
                        assert_eq!(files.len(), 1, "one node for fresh/{directory}/{name}");
                    }
                }
            }))
            .await
            .expect("Test task failed");
    }

    /// A layer drawn from a repository holding `kept.txt`, mounted at `mount` in a repository read
    /// through a [`HoldingFilesystem`], whose working tree holds the layer's file, a new one beside
    /// it and another in `mount/dir`: the layer's repository, the repository and the context over
    /// it.
    async fn exact_layer_fixture(
        immutable_store: Arc<dyn lore_storage::immutable_store::ImmutableStore>,
        mutable_store: Arc<dyn lore_storage::mutable_store::MutableStore>,
    ) -> (TestRepository, TestRepository, Arc<RepositoryContext>) {
        #[derive(serde::Serialize)]
        struct LayerConfig {
            layers: Vec<lore_revision::layer::Layer>,
        }

        let source = test_repository_create(
            immutable_store.clone(),
            mutable_store.clone(),
            RepositoryId::from(uuid::Uuid::now_v7()),
        )
        .await;
        test_file_write(&source.path.join("kept.txt"), b"kept");
        let layer_revision = test_commit_tree(&source, "Layer").await.revision();
        let (instance, exact, _, _) = exact_fixture(immutable_store, mutable_store).await;
        lore_revision::util::config::save(
            &LayerConfig {
                layers: vec![lore_revision::layer::Layer {
                    target_path: "mount".to_string(),
                    source_path: String::new(),
                    repository: source.repository.id,
                    metadata: None,
                    current: layer_revision,
                    staged: Hash::default(),
                }],
            },
            lore_revision::layer::layer_config_path(&exact).expect("Layer config path"),
        )
        .await
        .expect("Failed to write the layer set");
        std::fs::create_dir_all(instance.path.join("mount/dir")).expect("Create directory failed");
        test_file_write(&instance.path.join("mount/kept.txt"), b"kept");
        test_file_write(&instance.path.join("mount/new.txt"), b"new");
        test_file_write(&instance.path.join("mount/dir/new.txt"), b"new");
        (source, instance, exact)
    }

    /// A stage over an exact diff marks a layer's files in the layer's tree, as a status does, so
    /// the layer stages its new file and the parent holds nothing of the mount.
    #[tokio::test]
    async fn a_stage_over_an_exact_diff_marks_layer_files_in_the_layer() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let (source, instance, exact) =
                    exact_layer_fixture(immutable_store, mutable_store).await;

                let staged = stage_root(&instance, exact.clone()).await;

                let parent = state::State::deserialize(exact.clone(), staged)
                    .await
                    .expect("Failed to deserialize the parent state");
                let parent = staged_file_listing(exact.clone(), parent).await;
                assert!(
                    !parent.iter().any(|file| file.starts_with("mount/")),
                    "the parent holds the mount's files: {parent:?}"
                );
                let layer = lore_revision::layer::list(exact)
                    .await
                    .expect("Failed to read the layer set")
                    .pop()
                    .expect("The fixture configures one layer");
                assert!(!layer.staged.is_zero(), "the layer staged nothing");
                let layer_state =
                    state::State::deserialize(source.repository.clone(), layer.staged)
                        .await
                        .expect("Failed to deserialize the layer state");
                let layer_files = staged_file_listing(source.repository.clone(), layer_state).await;
                assert!(
                    layer_files.iter().any(|file| file.starts_with("new.txt ")),
                    "the layer left out its new file: {layer_files:?}"
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// A status over an exact diff scoped to a layer mount, or to a directory below it, marks
    /// nothing of the mount in the parent's tree, whether or not the scan was asked for: a scan
    /// started there would mark the layer's files as parent adds.
    #[tokio::test]
    async fn a_status_of_a_layer_mount_over_an_exact_diff_marks_nothing_in_the_parent() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        runtime()
            .spawn(LORE_CONTEXT.scope(execution, async move {
                let (_source, _instance, exact) =
                    exact_layer_fixture(immutable_store, mutable_store).await;

                for scan in [false, true] {
                    for path in ["mount", "mount/dir"] {
                        repository::status::status_boxed(
                            exact.clone(),
                            Some(vec![
                                lore_revision::util::path::RelativePath::new_from_initial_path(
                                    path,
                                )
                                .expect("A relative path"),
                            ]),
                            repository::status::StatusOptions {
                                staged: true,
                                scan,
                                check_dirty: false,
                                reset: false,
                                sync_point: false,
                                revision_only: false,
                                count: false,
                            },
                        )
                        .await
                        .expect("Status failed");
                    }
                }

                let (_, staged, _) = state::State::deserialize_current_and_staged(exact.clone())
                    .await
                    .expect("Failed to deserialize the states");
                if let Some(staged) = staged {
                    let mount = children_named(&exact, &staged, node::ROOT_NODE, "mount").await;
                    assert!(mount.is_empty(), "the parent holds a node for the mount");
                }
            }))
            .await
            .expect("Test task failed");
    }

    /// Resolution collects targets in completion order, and only the antichain
    /// built from them decides what the walk covers. A target list resolved all at
    /// once must therefore reach the tree it reaches when one resolution is ever
    /// in flight.
    ///
    /// What that catches is a result lost or left unreaped once several are in
    /// flight, which no other test sees: reaping one task instead of draining
    /// stages the first target and leaves the rest at their committed contents.
    #[tokio::test]
    async fn targets_staged_together_reach_the_same_tree_as_one_at_a_time() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                let together = stage_targets_and_list(
                    immutable_store.clone(),
                    mutable_store.clone(),
                    TargetDelivery::Together,
                )
                .await;
                let one_at_a_time = stage_targets_and_list(
                    immutable_store.clone(),
                    mutable_store.clone(),
                    TargetDelivery::OneAtATime,
                )
                .await;

                assert!(
                    !together.is_empty(),
                    "the fixture must stage something for the comparison to mean anything"
                );
                assert_eq!(
                    together, one_at_a_time,
                    "targets resolved at once must reach the same tree as targets resolved singly"
                );
            }))
            .await
            .expect("Test task failed");
    }

    /// The mode `signature`'s state records for `script.sh`.
    #[cfg(target_family = "unix")]
    async fn script_mode(repository: Arc<RepositoryContext>, signature: Hash) -> u16 {
        let state = state::State::deserialize(repository.clone(), signature)
            .await
            .expect("Failed to deserialize the state");
        let link = state
            .find_node_link(repository.clone(), "script.sh")
            .await
            .expect("The state must hold the file");
        state
            .node(repository, link.node)
            .await
            .expect("The node must read back")
            .mode
    }

    /// The mode a revision records is the one its file carried on disk, which the commit
    /// reads from the file it fragments. Only the executable bit is tracked, and a change to
    /// it alone is a modification the revision carries.
    ///
    /// An already-staged node is left alone, so the revision is committed between the two
    /// stages for the second to reach the mode.
    #[cfg(target_family = "unix")]
    #[tokio::test]
    async fn the_executable_bit_a_file_carries_reaches_the_revision() {
        use std::os::unix::fs::PermissionsExt;

        let repository_id = RepositoryId::from(uuid::Uuid::now_v7());
        let execution = setup_test_execution();

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                let tempdir = generate_tempdir();
                let path = tempdir.to_path_buf();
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
                .expect("Failed to initialize repository");

                let file_path = path.as_path().join("script.sh");
                test_file_write(file_path.as_path(), b"#!/bin/sh\necho unchanged");
                let set_mode = |mode: u32| {
                    std::fs::set_permissions(
                        file_path.as_path(),
                        std::fs::Permissions::from_mode(mode),
                    )
                    .expect("Failed to set test file mode");
                };
                let stage_all = async || {
                    let signature = file::stage::stage(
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
                    .expect("Failed to stage the test file");
                    script_mode(repository.clone(), signature).await
                };
                let commit_all = async || {
                    let signature = commit::commit_boxed(
                        repository.clone(),
                        &write_token,
                        CommitOptions {
                            message: String::new(),
                            link_messages: std::collections::HashMap::new(),
                            link: None,
                            layer_messages: std::collections::HashMap::new(),
                            layer: None,
                        },
                    )
                    .await
                    .expect("Failed to commit the test file");
                    let state = state::State::deserialize(repository.clone(), signature)
                        .await
                        .expect("Failed to deserialize the committed state");
                    let link = state
                        .find_node_link(repository.clone(), "script.sh")
                        .await
                        .expect("The committed state must hold the file");
                    assert!(
                        state
                            .node_change(repository.clone(), link.node)
                            .await
                            .expect("The delta must read back")
                            .is_some(),
                        "the revision must name the file among the nodes it changed"
                    );
                    script_mode(repository.clone(), signature).await
                };

                let executable = node::NodeFileMode::Executable.bits();

                set_mode(0o755);
                assert_eq!(
                    executable,
                    stage_all().await & executable,
                    "a staged add must record the bit the file carries"
                );
                assert_eq!(
                    executable,
                    commit_all().await & executable,
                    "the revision must record the bit"
                );

                set_mode(0o644);
                stage_all().await;
                assert_eq!(
                    0,
                    commit_all().await & executable,
                    "the revision must record the loss of the bit"
                );
            }))
            .await
            .expect("Test task failed");
    }

    #[tokio::test]
    async fn a_stage_scan_stages_a_file_a_directory_only_rule_names() {
        in_execution(async {
            let (repository, tempdir) = intermediate_repository().await;
            stage_paths(&repository, &tempdir, &["."], true, false).await;
            assert_file_in_and_directory_out(&repository, "a stage scan").await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_stage_of_a_file_a_directory_only_rule_names_stages_it() {
        in_execution(async {
            let (repository, tempdir) = intermediate_repository().await;
            stage_paths(
                &repository,
                &tempdir,
                &["src/Intermediate", "build/Intermediate"],
                false,
                false,
            )
            .await;
            assert_file_in_and_directory_out(&repository, "a stage of the paths").await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_stage_scan_stages_the_removal_of_a_file_a_directory_only_rule_names() {
        in_execution(async {
            let (ruled, _, tempdir) =
                ignoring_repository(&["src/Intermediate"], "Intermediate/\n").await;
            std::fs::remove_file(tempdir.join("src/Intermediate")).expect("Delete failed");
            stage_paths(&ruled, &tempdir, &["."], true, false).await;
            assert!(
                next_node(&ruled, "src/Intermediate")
                    .await
                    .is_staged_delete(),
                "the removal of src/Intermediate is not staged"
            );
        })
        .await;
    }

    /// A named stage of a tracked file removed from the working tree asks about it as the file the
    /// tree holds.
    #[tokio::test]
    async fn a_stage_of_a_removed_file_a_directory_only_rule_names_stages_its_removal() {
        in_execution(async {
            let (ruled, _, tempdir) =
                ignoring_repository(&["src/Intermediate"], "Intermediate/\n").await;
            std::fs::remove_file(tempdir.join("src/Intermediate")).expect("Delete failed");
            stage_paths(&ruled, &tempdir, &["src/Intermediate"], false, false).await;
            assert!(
                next_node(&ruled, "src/Intermediate")
                    .await
                    .is_staged_delete(),
                "the removal of src/Intermediate is not staged"
            );
        })
        .await;
    }

    /// A stage of a tracked file the working tree replaced with a directory a directory-only rule
    /// names stages the file's removal and leaves out what the directory holds, scanning or naming
    /// the path: the file the tree holds is asked about as a file.
    #[tokio::test]
    async fn a_stage_of_a_file_replaced_by_a_directory_a_directory_only_rule_names_stages_its_removal()
     {
        for (name, scan) in [(".", true), ("src/Intermediate", false)] {
            in_execution(async move {
                let (ruled, tempdir) = replaced_intermediate_repository("Intermediate/\n").await;
                stage_paths(&ruled, &tempdir, &[name], scan, false).await;
                assert!(
                    next_node(&ruled, "src/Intermediate")
                        .await
                        .is_staged_delete(),
                    "a stage of {name} left the removal of the file src/Intermediate unstaged"
                );
                assert!(
                    !holds(&ruled, &next_tree(&ruled).await, "src/Intermediate/a.txt").await,
                    "a stage of {name} took in src/Intermediate/a.txt, which the rule excludes"
                );
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_staged_move_to_a_file_a_directory_only_rule_names_is_staged() {
        in_execution(async {
            let (ruled, _, tempdir) =
                ignoring_repository(&["src/Intermediate"], "Intermediate/\n").await;
            let root = tempdir.to_path_buf();
            std::fs::create_dir_all(root.join("lib")).expect("Create directory failed");
            std::fs::rename(root.join("src/Intermediate"), root.join("lib/Intermediate"))
                .expect("Move failed");
            file::stage::stage_move(
                ruled.clone(),
                ruled
                    .try_write_token()
                    .expect("The repository was opened for writing"),
                root.join("src/Intermediate").to_string_lossy().to_string(),
                root.join("lib/Intermediate").to_string_lossy().to_string(),
                StageOptions::default(),
            )
            .await
            .expect("Stage move failed");
            assert!(
                next_node(&ruled, "lib/Intermediate").await.is_staged(),
                "the move to lib/Intermediate is not staged"
            );
        })
        .await;
    }

    /// A `stage move` of a path a status scan listed as untracked is refused as a path the
    /// repository does not hold, as it is where no scan has listed the path: the scan's dirty
    /// mark does not make the untracked path a move's source.
    #[tokio::test]
    async fn a_stage_move_of_a_scanned_untracked_directory_is_refused() {
        in_execution(async {
            let (repository, tempdir) = committed_repository("", &["B/keep.txt".to_string()]).await;
            let root = tempdir.to_path_buf();

            std::fs::create_dir_all(root.join("U")).expect("Create directory failed");
            test_file_write(root.join("U/u1.txt").as_path(), b"u1");
            test_file_write(root.join("U/u2.txt").as_path(), b"u2");

            lore_revision::repository::status::status_boxed(
                repository.clone(),
                None,
                lore_revision::repository::status::StatusOptions {
                    staged: false,
                    scan: true,
                    check_dirty: false,
                    reset: false,
                    sync_point: false,
                    revision_only: false,
                    count: false,
                },
            )
            .await
            .expect("Status scan failed");

            let (_, staged, _) = state::State::deserialize_current_and_staged(repository.clone())
                .await
                .expect("Deserialize failed");
            let staged = staged.expect("The scan persists the node it created");
            let untracked = staged
                .find_node_link(repository.clone(), "U")
                .await
                .expect("The scan listed U")
                .node;
            let node = staged
                .node(repository.clone(), untracked)
                .await
                .expect("Failed to read the scanned node");
            assert!(
                node.is_dirty_add() && !node.is_staged(),
                "the scan left U a dirty add, unstaged"
            );

            std::fs::rename(root.join("U"), root.join("B/U")).expect("Move failed");

            let error = file::stage::stage_move(
                repository.clone(),
                repository
                    .try_write_token()
                    .expect("The repository was opened for writing"),
                root.join("U").to_string_lossy().to_string(),
                root.join("B/U").to_string_lossy().to_string(),
                StageOptions::default(),
            )
            .await
            .expect_err("Stage move of a scanned untracked directory succeeded");
            assert!(
                error.is_node_not_found(),
                "stage move of a scanned untracked directory failed as {error:?}, not NodeNotFound"
            );
            assert!(
                !holds(&repository, &next_tree(&repository).await, "B/U").await,
                "the refused move left B/U staged"
            );
        })
        .await;
    }

    /// Pins that [`stage::stage_single_node`], which staging a link and realizing a tree reach,
    /// asks about a link as the directory it mounts: `Mount/` leaves out a link mounted at `Mount`.
    #[tokio::test]
    async fn a_directory_only_rule_naming_a_mount_leaves_out_the_link() {
        in_execution(async {
            let (repository, _tempdir) = committed_repository("Mount/\n", &[]).await;
            let link = stage::stage_single_node(
                repository.clone(),
                next_tree(&repository).await,
                relative_path("Mount"),
                node::Node {
                    flags: NodeFlags::Link.bits(),
                    ..Default::default()
                },
                Arc::default(),
                None,
                lore_revision::filter::FilterMode::Full,
            )
            .await
            .expect("Stage failed");
            assert!(!link.is_valid(), "the link mounted at Mount was staged");
        })
        .await;
    }

    /// A staging scan leaves out a file directly in a directory the ignore file excludes, where a
    /// re-inclusion such as `!*/Saved/*/Keep/` reaches below a directory of the file's name, and
    /// stages the file that re-inclusion brings back.
    #[tokio::test]
    async fn a_stage_scan_leaves_out_a_file_a_deeper_re_inclusion_does_not_reach() {
        in_execution(async {
            let (repository, tempdir) =
                committed_repository("Saved/\n!*/Saved/*/Keep/\n", &[]).await;
            let root = tempdir.to_path_buf();
            for file in ["Game/Saved/Logs/Keep/k.log", "Game/Saved/direct.log"] {
                let path = root.join(file);
                std::fs::create_dir_all(path.parent().expect("A file has a parent"))
                    .expect("Create directory failed");
                test_file_write(path.as_path(), file.as_bytes());
            }
            stage_paths(&repository, &root, &["."], true, false).await;
            let tree = next_tree(&repository).await;
            assert!(
                holds(&repository, &tree, "Game/Saved/Logs/Keep/k.log").await,
                "the stage left out Game/Saved/Logs/Keep/k.log"
            );
            assert!(
                !holds(&repository, &tree, "Game/Saved/direct.log").await,
                "the stage took in Game/Saved/direct.log, which the ignore file excludes"
            );
        })
        .await;
    }

    /// A stage of an unchanged sparse tree stages no deletion of the files its view leaves out of
    /// the working tree, scanning or not, forced or not: a forced stage walks the tree as a scan
    /// does, and a deletion driven by absence asks the view.
    #[tokio::test]
    async fn a_stage_scan_of_a_sparse_tree_stages_no_deletion() {
        for (scan, force) in [(false, false), (false, true), (true, false), (true, true)] {
            in_execution(async move {
                let (repository, tempdir) = sparse_repository().await;
                stage_paths(&repository, &tempdir, &["."], scan, force).await;
                let deleted = sparse_files_marked(&repository, node::Node::is_staged_delete).await;
                assert!(
                    deleted.is_empty(),
                    "a stage, scanning {scan} and forced {force}, staged the deletion of files \
                     the view excludes: {deleted:?}"
                );
            })
            .await;
        }
    }

    /// A stage keeps what the view excludes below a directory removed from a sparse tree, scanning
    /// or not, forced or not.
    #[tokio::test]
    async fn a_stage_scan_of_a_sparse_tree_keeps_what_the_view_excludes_below_a_removed_directory()
    {
        for (scan, force) in [(false, false), (false, true), (true, false), (true, true)] {
            in_execution(async move {
                let (repository, tempdir) = sparse_repository().await;
                std::fs::remove_dir_all(tempdir.join("Engine")).expect("Delete failed");
                std::fs::remove_dir_all(tempdir.join("Game/Content")).expect("Delete failed");
                stage_paths(&repository, &tempdir, &["."], scan, force).await;
                let deleted = sparse_files_marked(&repository, node::Node::is_staged_delete).await;
                assert!(
                    deleted.is_empty(),
                    "a stage, scanning {scan} and forced {force}, staged the deletion of files \
                     the view excludes: {deleted:?}"
                );
            })
            .await;
        }
    }

    /// A named stage of a file a sparse tree's view excludes stages no deletion of it, forced or
    /// not.
    #[tokio::test]
    async fn a_stage_of_a_file_the_view_excludes_stages_no_deletion() {
        for force in [false, true] {
            in_execution(async move {
                let (repository, tempdir) = sparse_repository().await;
                stage_paths(
                    &repository,
                    &tempdir,
                    &["top.txt", "Engine/Build/b.txt"],
                    false,
                    force,
                )
                .await;
                let deleted = sparse_files_marked(&repository, node::Node::is_staged_delete).await;
                assert!(
                    deleted.is_empty(),
                    "a stage of the paths, forced {force}, staged the deletion of files the view \
                     excludes: {deleted:?}"
                );
            })
            .await;
        }
    }

    /// A staging scan stages the removal of a committed file the ignore file excludes below a
    /// directory removed from the working tree, with the file beside it, scanning the tree or the
    /// directory, forced or not: the tree tracks the file, so the ignore file has no say over it.
    #[tokio::test]
    async fn a_stage_scan_stages_the_removal_of_a_tracked_file_the_ignore_file_excludes() {
        for name in [".", "Plugins/Foo"] {
            for force in [false, true] {
                in_execution(async move {
                    let (ruled, _, tempdir) = ignoring_repository(
                        &["Plugins/Foo/Binaries/foo.dll", "Plugins/Foo/foo.uplugin"],
                        "Binaries/\n",
                    )
                    .await;
                    std::fs::remove_dir_all(tempdir.join("Plugins/Foo")).expect("Delete failed");
                    stage_paths(&ruled, &tempdir, &[name], true, force).await;
                    assert!(
                        next_node(&ruled, "Plugins/Foo/Binaries/foo.dll")
                            .await
                            .is_staged_delete(),
                        "a stage of {name}, forced {force}, left the removal of \
                         Plugins/Foo/Binaries/foo.dll unstaged"
                    );
                    assert!(
                        next_node(&ruled, "Plugins/Foo/foo.uplugin")
                            .await
                            .is_staged_delete(),
                        "a stage of {name}, forced {force}, left the removal of \
                         Plugins/Foo/foo.uplugin unstaged"
                    );
                })
                .await;
            }
        }
    }

    /// A staging scan takes back the staged add of a file the ignore file excludes below a directory
    /// removed from the working tree, as it does for any other staged add there: the ignore file
    /// leaves out no staged node, as status and unstage read it.
    #[tokio::test]
    async fn a_stage_scan_takes_back_a_staged_ignored_file_below_a_removed_directory() {
        in_execution(async {
            let (ruled, _, tempdir) =
                ignoring_repository(&["Plugins/Foo/foo.uplugin"], "Binaries/\n").await;
            let root = tempdir.to_path_buf();
            std::fs::create_dir_all(root.join("Plugins/Foo/Binaries"))
                .expect("Create directory failed");
            test_file_write(root.join("Plugins/Foo/Binaries/new.dll").as_path(), b"new");
            stage_paths(
                &ruled,
                &root,
                &["Plugins/Foo/Binaries/new.dll"],
                false,
                true,
            )
            .await;
            assert!(
                next_node(&ruled, "Plugins/Foo/Binaries/new.dll")
                    .await
                    .is_staged_add(),
                "the forced stage of Plugins/Foo/Binaries/new.dll staged no add"
            );
            std::fs::remove_dir_all(root.join("Plugins/Foo")).expect("Delete failed");
            stage_paths(&ruled, &root, &["."], true, false).await;
            let tree = next_tree(&ruled).await;
            let left = tree
                .find_node(ruled.clone(), "Plugins/Foo/Binaries/new.dll")
                .await
                .ok();
            assert!(
                left.is_none_or(|node| !node.is_staged_add()),
                "a stage scan left the add of Plugins/Foo/Binaries/new.dll staged: {left:?}"
            );
        })
        .await;
    }

    /// A layout of a working tree: each path with the content of the file there, a path ending
    /// in `/` standing for an empty directory.
    type Layout<'a> = &'a [(&'a str, &'a str)];

    /// Writes `layout` below `root`, creating the directories each path lies in.
    fn write_layout(root: &std::path::Path, layout: Layout<'_>) {
        for (path, content) in layout {
            if let Some(directory) = path.strip_suffix('/') {
                std::fs::create_dir_all(root.join(directory)).expect("Create directory failed");
                continue;
            }
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().expect("a parent")).expect("create parent");
            test_file_write(&file, content.as_bytes());
        }
    }

    /// Removes everything below `root` but the control directory. Deleting and creating afresh
    /// is the only way to be sure of the case on disk on a file system that folds case.
    fn clear_working_tree(root: &std::path::Path) {
        for entry in std::fs::read_dir(root).expect("read root") {
            let entry = entry.expect("entry");
            if entry.file_name() == ".lore" {
                continue;
            }
            if entry.file_type().expect("file type").is_dir() {
                std::fs::remove_dir_all(entry.path()).expect("remove directory");
            } else {
                std::fs::remove_file(entry.path()).expect("remove file");
            }
        }
    }

    /// Every path below `root` but the control directory, with a file's content, a symbolic
    /// link's target after `-> `, and `None` for a directory: [`working_tree`], which reads
    /// through a link, for a working tree that may hold one.
    fn held_below(root: &std::path::Path) -> std::collections::BTreeMap<String, Option<Vec<u8>>> {
        fn walk(
            root: &std::path::Path,
            directory: &std::path::Path,
            into: &mut std::collections::BTreeMap<String, Option<Vec<u8>>>,
        ) {
            for entry in std::fs::read_dir(directory).expect("Failed to list directory") {
                let entry = entry.expect("Failed to read directory entry");
                let path = entry.path();
                let relative = path
                    .strip_prefix(root)
                    .expect("Entry outside the root")
                    .to_string_lossy()
                    .replace('\\', "/");
                if relative == ".lore" {
                    continue;
                }
                let kind = entry.file_type().expect("file type");
                if kind.is_symlink() {
                    let target = std::fs::read_link(&path).expect("read link");
                    let shown = format!("-> {}", target.to_string_lossy());
                    into.insert(relative, Some(shown.into_bytes()));
                } else if kind.is_dir() {
                    into.insert(relative, None);
                    walk(root, &path, into);
                } else {
                    let content = std::fs::read(&path).expect("Failed to read file");
                    into.insert(relative, Some(content));
                }
            }
        }
        let mut into = std::collections::BTreeMap::new();
        walk(root, root, &mut into);
        into
    }

    /// Whether the file system the tests stage on holds two spellings of one name side by side.
    fn spellings_coexist() -> bool {
        !case_insensitive(&generate_tempdir())
    }

    /// Every file of the tree `signature` holds, and every directory holding nothing as `dir/`,
    /// each with its staged action: `A`, `M`, `D`, `R` for a move, or `-`. Sorted.
    async fn staged_layout(
        repository: &Arc<RepositoryContext>,
        signature: Hash,
    ) -> Vec<(String, &'static str)> {
        /// Adds `first` and each sibling after it, a directory by what it holds; only a child
        /// directory recurses, so the depth is the tree's, not the number of siblings.
        async fn walk(
            repository: &Arc<RepositoryContext>,
            state: &state::State,
            first: node::NodeID,
            prefix: &str,
            into: &mut Vec<(String, &'static str)>,
        ) {
            let mut next = Some(first);
            while let Some(node) = next {
                let block = state
                    .block(repository.clone(), node::NodeBlock::index(node))
                    .await
                    .expect("read block");
                block
                    .deserialize_nametable_for_tests(repository.clone())
                    .await
                    .expect("read name table");
                let index = node::Node::index(node);
                let name = block.node_name_clone(node).expect("read node name");
                let entry = block.node(index);
                let action = if entry.is_staged_delete() {
                    "D"
                } else if entry.is_staged_add() {
                    "A"
                } else if entry.is_staged_move() {
                    "R"
                } else if entry.is_staged_modify() {
                    "M"
                } else {
                    "-"
                };
                let path = format!("{prefix}{name}");
                next = entry.sibling();
                match (
                    entry.is_directory(),
                    entry.is_directory().then(|| entry.child()),
                ) {
                    (true, Some(Some(child))) => {
                        Box::pin(walk(repository, state, child, &format!("{path}/"), into)).await;
                    }
                    (true, _) => into.push((format!("{path}/"), action)),
                    (false, _) => into.push((path, action)),
                }
            }
        }
        let state = state::State::deserialize(repository.clone(), signature)
            .await
            .expect("Failed to deserialize the staged state");
        let mut into = Vec::new();
        let root = state
            .block(repository.clone(), 0)
            .await
            .expect("Failed to read the root block");
        if let Some(child) = root.node(0).child() {
            walk(repository, &state, child, "", &mut into).await;
        }
        into.sort();
        into
    }

    /// The layout of the tree the next commit of `repository` takes ([`staged_layout`]).
    async fn next_layout(repository: &Arc<RepositoryContext>) -> Vec<(String, &'static str)> {
        let signature = next_tree(repository).await.revision();
        staged_layout(repository, signature).await
    }

    /// What one stage left: whether it succeeded, the tree it staged where it did, the tree the
    /// instance's next commit takes afterwards, and the working tree before and after, each path
    /// with a file's content.
    #[derive(Debug)]
    struct CaseStage {
        staged: bool,
        /// The failure the stage answered, none where it succeeded.
        error: Option<stage::StageError>,
        tree: Vec<(String, &'static str)>,
        next: Vec<(String, &'static str)>,
        before: std::collections::BTreeMap<String, Option<Vec<u8>>>,
        after: std::collections::BTreeMap<String, Option<Vec<u8>>>,
    }

    impl CaseStage {
        /// The working tree after the stage, each file with its content as text, a directory
        /// as `dir/`.
        fn on_disk(&self) -> Vec<(String, String)> {
            self.after
                .iter()
                .map(|(path, content)| match content {
                    Some(content) => (path.clone(), String::from_utf8_lossy(content).into_owned()),
                    None => (format!("{path}/"), String::new()),
                })
                .collect()
        }
    }

    /// The paths of `layout` with their content, as [`CaseStage::on_disk`] lists them, directories
    /// left out except where `layout` names one.
    fn expected_on_disk(layout: Layout<'_>) -> Vec<(String, String)> {
        let mut expected: Vec<(String, String)> = layout
            .iter()
            .map(|(path, content)| ((*path).to_string(), (*content).to_string()))
            .collect();
        expected.sort();
        expected
    }

    /// [`CaseStage::on_disk`] with the directories left out, which the layouts name only where
    /// one is empty.
    fn files_on_disk(stage: &CaseStage) -> Vec<(String, String)> {
        let mut files: Vec<(String, String)> = stage
            .on_disk()
            .into_iter()
            .filter(|(path, _)| {
                !path.ends_with('/')
                    || !stage
                        .after
                        .keys()
                        .any(|held| held.starts_with(path.as_str()))
            })
            .collect();
        files.sort();
        files
    }

    /// Whether `tree`, a staged layout, holds every path and every directory on the way to one
    /// under one spelling, so no directory holds two nodes whose names fold to one.
    fn one_spelling_per_folded_path(tree: &[(String, &'static str)]) -> bool {
        let mut spelled = std::collections::BTreeMap::new();
        for (path, _) in tree {
            let path = path.trim_end_matches('/');
            for (end, _) in path.match_indices('/').chain([(path.len(), "")]) {
                let held = &path[..end];
                if *spelled.entry(held.to_lowercase()).or_insert(held) != held {
                    return false;
                }
            }
        }
        true
    }

    /// The tree `committed` builds: each path with `-`.
    fn unchanged(committed: Layout<'_>) -> Vec<(String, &'static str)> {
        let mut tree: Vec<(String, &'static str)> = committed
            .iter()
            .map(|(path, _)| ((*path).to_string(), "-"))
            .collect();
        tree.sort();
        tree
    }

    /// `pairs` as a staged layout, sorted.
    fn layout_of(pairs: &[(&str, &'static str)]) -> Vec<(String, &'static str)> {
        let mut tree: Vec<(String, &'static str)> = pairs
            .iter()
            .map(|(path, action)| ((*path).to_string(), *action))
            .collect();
        tree.sort();
        tree
    }

    /// Commits `committed` in a repository of its own, replaces the working tree with `on_disk`,
    /// and stages `given`, paths below the root (`""` the root itself), under `case_change`,
    /// scanning where `scan` asks, in an execution with `globals`. Runs in the caller's
    /// execution, which [`in_execution`] gives a test.
    async fn stage_layout(
        committed: Layout<'_>,
        on_disk: Layout<'_>,
        given: &[&str],
        case_change: stage::StageCaseChange,
        scan: bool,
        globals: LoreGlobalArgs,
    ) -> CaseStage {
        stage_layout_with(
            committed,
            on_disk,
            given,
            case_change,
            scan,
            globals,
            |_| {},
        )
        .await
    }

    /// [`stage_layout`], which has `prepare` change the working tree once `on_disk` is written,
    /// before the stage reads it. The stage reads the ignore file and the view the working tree
    /// then holds.
    async fn stage_layout_with(
        committed: Layout<'_>,
        on_disk: Layout<'_>,
        given: &[&str],
        case_change: stage::StageCaseChange,
        scan: bool,
        globals: LoreGlobalArgs,
        prepare: impl FnOnce(&std::path::Path),
    ) -> CaseStage {
        let (immutable_store, mutable_store, _) =
            test_store_create().await.expect("Failed to create stores");
        let fixture = test_repository_create(
            immutable_store,
            mutable_store,
            RepositoryId::from(uuid::Uuid::now_v7()),
        )
        .await;
        write_layout(&fixture.path, committed);
        test_commit_tree(&fixture, "Initial").await;
        clear_working_tree(&fixture.path);
        write_layout(&fixture.path, on_disk);
        prepare(&fixture.path);
        let before = held_below(&fixture.path);
        let repository = Arc::new(
            fixture.repository.to_filter_context(
                lore_revision::repository::load_filter(&fixture.path)
                    .expect("Failed to load the filter"),
            ),
        );

        let targets: Vec<LoreString> = given
            .iter()
            .map(|name| {
                LoreString::from(&if name.is_empty() {
                    fixture.path.clone()
                } else {
                    fixture.path.join(name)
                })
            })
            .collect();
        let staged = LORE_CONTEXT
            .scope(
                test_execution_with(globals),
                file::stage::stage(
                    repository.clone(),
                    &fixture.write_token,
                    LoreArray::from_vec(targets),
                    StageOptions {
                        case_change,
                        scan,
                        ..Default::default()
                    },
                ),
            )
            .await;
        let tree = match &staged {
            Ok(signature) => staged_layout(&repository, *signature).await,
            Err(_) => Vec::new(),
        };
        CaseStage {
            staged: staged.is_ok(),
            error: staged.err(),
            tree,
            next: next_layout(&repository).await,
            before,
            after: held_below(&fixture.path),
        }
    }

    /// The global arguments of a plain stage.
    fn plain() -> LoreGlobalArgs {
        LoreGlobalArgs::default()
    }

    /// The global arguments of a dry run.
    fn dry_run() -> LoreGlobalArgs {
        LoreGlobalArgs {
            dry_run: 1,
            ..Default::default()
        }
    }

    /// The global arguments of a forced stage.
    fn forced() -> LoreGlobalArgs {
        LoreGlobalArgs {
            force: 1,
            ..Default::default()
        }
    }

    /// Stages one layout as a dry run and for real, each in a repository of its own, and checks
    /// that the dry run changed nothing on disk and nothing the instance holds staged, and that
    /// it succeeded or failed as the stage did and staged the tree the stage staged. Answers the
    /// stage's outcome.
    async fn dry_run_matches_stage(
        committed: Layout<'_>,
        on_disk: Layout<'_>,
        given: &[&str],
        case_change: stage::StageCaseChange,
        scan: bool,
    ) -> CaseStage {
        let dry = stage_layout(committed, on_disk, given, case_change, scan, dry_run()).await;
        let real = stage_layout(committed, on_disk, given, case_change, scan, plain()).await;
        assert_eq!(
            dry.before, dry.after,
            "the dry run changed the working tree"
        );
        assert_eq!(
            dry.next,
            unchanged(committed),
            "the dry run stored a staged tree"
        );
        assert_eq!(
            (dry.staged, &dry.tree),
            (real.staged, &real.tree),
            "the dry run staged other than the stage"
        );
        real
    }

    /// A walk listing a tracked file beside another spelling of its name: with the same content,
    /// `Keep` drops the other spelling and stages nothing, and `Rename` takes the other spelling,
    /// dropping the tree's; with other content both fail and keep both files. A dry run stages
    /// what the stage does and moves nothing, and a forced stage succeeds or fails as the stage
    /// does and leaves the same files on disk.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_walk_of_a_file_spelled_two_ways_follows_the_case_option() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Orange.txt", "held")];
            let alike: Layout<'_> = &[("Orange.txt", "held"), ("orange.txt", "held")];
            let apart: Layout<'_> = &[("Orange.txt", "held"), ("orange.txt", "other")];
            for (case_change, on_disk, staged, tree, disk) in [
                (
                    stage::StageCaseChange::Keep,
                    alike,
                    true,
                    unchanged(committed),
                    &[("Orange.txt", "held")][..],
                ),
                (
                    stage::StageCaseChange::Rename,
                    alike,
                    true,
                    layout_of(&[("orange.txt", "R")]),
                    &[("orange.txt", "held")][..],
                ),
                (
                    stage::StageCaseChange::Keep,
                    apart,
                    false,
                    Vec::new(),
                    apart,
                ),
                (
                    stage::StageCaseChange::Rename,
                    apart,
                    false,
                    Vec::new(),
                    apart,
                ),
            ] {
                let label = format!("{case_change:?}, {on_disk:?}");
                let stage =
                    dry_run_matches_stage(committed, on_disk, &[""], case_change, true).await;
                assert_eq!(stage.staged, staged, "{label}: {stage:?}");
                assert_eq!(stage.tree, tree, "{label}");
                assert_eq!(files_on_disk(&stage), expected_on_disk(disk), "{label}");
                if !staged {
                    assert_eq!(stage.next, unchanged(committed), "{label}");
                }
                let forced_stage =
                    stage_layout(committed, on_disk, &[""], case_change, true, forced()).await;
                assert_eq!(
                    forced_stage.staged, staged,
                    "{label}, forced: {forced_stage:?}"
                );
                assert_eq!(
                    files_on_disk(&forced_stage),
                    expected_on_disk(disk),
                    "{label}, forced"
                );
            }
        })
        .await;
    }

    /// What a symbolic link under the other spelling of a directory meets under the tree's
    /// spelling, at the same name.
    #[cfg(unix)]
    #[derive(Clone, Copy, Debug)]
    enum LinkMeets {
        /// The regular file the link points at.
        TheFileItNames,
        /// A regular file the link does not point at.
        AnUnrelatedFile,
        /// A link whose target is the same text.
        ALinkAlike,
        /// A link whose target is other text.
        ALinkOtherwise,
        /// A link whose target is other text, both naming nothing.
        ADanglingLinkOtherwise,
    }

    /// The name of the link under the other spelling of `Dir_Net`, the target of the entry under
    /// the tree's spelling where that entry is a link (`None` for the file `A.txt`), and the
    /// target of the link under the other spelling, for what `meets` describes.
    #[cfg(unix)]
    fn link_layout(meets: LinkMeets) -> (&'static str, Option<&'static str>, &'static str) {
        match meets {
            LinkMeets::TheFileItNames => ("A.txt", None, "../Dir_Net/A.txt"),
            LinkMeets::AnUnrelatedFile => ("A.txt", None, "../Other.txt"),
            LinkMeets::ALinkAlike => ("L", Some("../Other.txt"), "../Other.txt"),
            LinkMeets::ALinkOtherwise => ("L", Some("../Other.txt"), "../Dir_Net/A.txt"),
            LinkMeets::ADanglingLinkOtherwise => ("L", Some("../Missing.txt"), "../Absent.txt"),
        }
    }

    /// Creates below `root` the links [`link_layout`] describes for `meets`.
    #[cfg(unix)]
    fn place_links(root: &std::path::Path, meets: LinkMeets) {
        let (name, held_target, link_target) = link_layout(meets);
        if let Some(target) = held_target {
            std::os::unix::fs::symlink(target, root.join("Dir_Net").join(name))
                .expect("create the link under the tree's spelling");
        }
        std::os::unix::fs::symlink(link_target, root.join("Dir_net").join(name))
            .expect("create the link under the other spelling");
    }

    /// A merge of two spellings of a directory that meets a link against the file it names, or two
    /// dangling links of other target text, fails as a stage, a forced stage and a dry run, and
    /// changes nothing on disk or staged: under `Keep`, whether a walk or targets reach it, and
    /// under `Rename`, which a walk reaches.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_merge_meeting_links_fails_forced_or_as_a_dry_run() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "held"), ("Other.txt", "other")];
            let on_disk: Layout<'_> = &[
                ("Dir_Net/A.txt", "held"),
                ("Other.txt", "other"),
                ("Dir_net/C.txt", "c"),
            ];
            let mut wrong = Vec::new();
            for meets in [LinkMeets::TheFileItNames, LinkMeets::ADanglingLinkOtherwise] {
                for given in [&[""][..], &["Dir_Net/A.txt", "Dir_net/C.txt"]] {
                    for case_change in
                        [stage::StageCaseChange::Keep, stage::StageCaseChange::Rename]
                    {
                        if matches!(case_change, stage::StageCaseChange::Rename) && given.len() > 1
                        {
                            continue;
                        }
                        for globals in [plain(), forced(), dry_run()] {
                            let stage = stage_layout_with(
                                committed,
                                on_disk,
                                given,
                                case_change,
                                true,
                                globals.clone(),
                                |root| place_links(root, meets),
                            )
                            .await;
                            if stage.staged
                                || stage.before != stage.after
                                || stage.next != unchanged(committed)
                            {
                                wrong.push(format!(
                                    "{meets:?}, {given:?}, {case_change:?}, force {}, dry run {}: \
                                     staged {} {:?}",
                                    globals.force, globals.dry_run, stage.staged, stage.tree
                                ));
                            }
                        }
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// Stages under `Keep` a tree holding `Dir_Net/A.txt` and `Other.txt` over a working tree that
    /// also holds `Dir_net/C.txt` and a link under `Dir_net` meeting what `meets` describes under
    /// `Dir_Net`, given the two files as targets, or where `walk` says so, the root. The merge of
    /// the two spellings does not follow links: a link and a regular file are two entries, and two
    /// links are alike only where their targets are the same text. Alike, the duplicate link is
    /// dropped and the stage succeeds with `C.txt` merged and staged below the tree's spelling;
    /// otherwise the stage fails, and both entries stand as they did.
    #[cfg(unix)]
    async fn assert_keep_merge_of_a_link(meets: LinkMeets, walk: bool) {
        let committed: Layout<'_> = &[("Dir_Net/A.txt", "held"), ("Other.txt", "other")];
        let on_disk: Layout<'_> = &[
            ("Dir_Net/A.txt", "held"),
            ("Other.txt", "other"),
            ("Dir_net/C.txt", "c"),
        ];
        let (name, _, link_target) = link_layout(meets);
        let given: &[&str] = if walk {
            &[""]
        } else {
            &["Dir_Net/A.txt", "Dir_net/C.txt"]
        };
        let stage = stage_layout_with(
            committed,
            on_disk,
            given,
            stage::StageCaseChange::Keep,
            true,
            plain(),
            |root| place_links(root, meets),
        )
        .await;
        let label = format!("{meets:?}, walk {walk}");
        if matches!(meets, LinkMeets::ALinkAlike) {
            assert!(stage.staged, "{label}: {stage:?}");
            let link = format!("-> {link_target}").into_bytes();
            let expected: std::collections::BTreeMap<String, Option<Vec<u8>>> = [
                ("Dir_Net", None),
                ("Dir_Net/A.txt", Some(b"held".to_vec())),
                ("Dir_Net/C.txt", Some(b"c".to_vec())),
                ("Dir_Net/L", Some(link)),
                ("Other.txt", Some(b"other".to_vec())),
            ]
            .into_iter()
            .map(|(path, content)| (path.to_string(), content))
            .collect();
            assert_eq!(stage.after, expected, "{label}");
            assert_eq!(
                stage.tree,
                layout_of(&[
                    ("Dir_Net/A.txt", "-"),
                    ("Dir_Net/C.txt", "A"),
                    ("Other.txt", "-")
                ]),
                "{label}"
            );
            return;
        }
        assert!(!stage.staged, "{label}: the stage must fail: {stage:?}");
        for path in [format!("Dir_Net/{name}"), format!("Dir_net/{name}")] {
            assert_eq!(
                stage.after.get(&path),
                stage.before.get(&path),
                "{label}: {path} must stand as it did: {stage:?}"
            );
        }
        assert_eq!(stage.next, unchanged(committed), "{label}");
    }

    /// Under `Keep`, a stage given targets fails where the other spelling holds a link to the
    /// tree's file under that file's name, and replaces nothing ([`assert_keep_merge_of_a_link`]).
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_of_targets_fails_on_a_link_against_the_file_it_names() {
        if !spellings_coexist() {
            return;
        }
        in_execution(assert_keep_merge_of_a_link(
            LinkMeets::TheFileItNames,
            false,
        ))
        .await;
    }

    /// Under `Keep`, a walk fails where the other spelling holds a link to the tree's file under
    /// that file's name, and replaces nothing ([`assert_keep_merge_of_a_link`]).
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_walk_fails_on_a_link_against_the_file_it_names() {
        if !spellings_coexist() {
            return;
        }
        in_execution(assert_keep_merge_of_a_link(LinkMeets::TheFileItNames, true)).await;
    }

    /// Under `Keep`, a stage given targets fails where the other spelling holds a link under the
    /// name of a file it does not point at, and replaces nothing ([`assert_keep_merge_of_a_link`]).
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_of_targets_fails_on_a_link_against_an_unrelated_file() {
        if !spellings_coexist() {
            return;
        }
        in_execution(assert_keep_merge_of_a_link(
            LinkMeets::AnUnrelatedFile,
            false,
        ))
        .await;
    }

    /// Under `Keep`, a walk fails where the other spelling holds a link under the name of a file
    /// it does not point at, and replaces nothing ([`assert_keep_merge_of_a_link`]).
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_walk_fails_on_a_link_against_an_unrelated_file() {
        if !spellings_coexist() {
            return;
        }
        in_execution(assert_keep_merge_of_a_link(
            LinkMeets::AnUnrelatedFile,
            true,
        ))
        .await;
    }

    /// Under `Keep`, a stage given targets drops a link under the other spelling where the tree's
    /// spelling holds a link of the same target text, and merges the rest
    /// ([`assert_keep_merge_of_a_link`]).
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_of_targets_drops_a_link_alike() {
        if !spellings_coexist() {
            return;
        }
        in_execution(assert_keep_merge_of_a_link(LinkMeets::ALinkAlike, false)).await;
    }

    /// Under `Keep`, a walk drops a link under the other spelling where the tree's spelling holds
    /// a link of the same target text, and merges the rest ([`assert_keep_merge_of_a_link`]).
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_walk_drops_a_link_alike() {
        if !spellings_coexist() {
            return;
        }
        in_execution(assert_keep_merge_of_a_link(LinkMeets::ALinkAlike, true)).await;
    }

    /// Under `Keep`, a stage given targets fails where the two spellings hold links of one name
    /// with other target text, and replaces neither ([`assert_keep_merge_of_a_link`]).
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_of_targets_fails_on_two_links_with_other_targets() {
        if !spellings_coexist() {
            return;
        }
        in_execution(assert_keep_merge_of_a_link(
            LinkMeets::ALinkOtherwise,
            false,
        ))
        .await;
    }

    /// Under `Keep`, a stage given targets fails where the two spellings hold links of one name
    /// with other target text, each naming nothing, and replaces neither
    /// ([`assert_keep_merge_of_a_link`]).
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_of_targets_fails_on_two_dangling_links_with_other_targets() {
        if !spellings_coexist() {
            return;
        }
        in_execution(assert_keep_merge_of_a_link(
            LinkMeets::ADanglingLinkOtherwise,
            false,
        ))
        .await;
    }

    /// Under `Keep`, a walk fails where the two spellings hold links of one name with other
    /// target text, each naming nothing, and replaces neither ([`assert_keep_merge_of_a_link`]).
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_walk_fails_on_two_dangling_links_with_other_targets() {
        if !spellings_coexist() {
            return;
        }
        in_execution(assert_keep_merge_of_a_link(
            LinkMeets::ADanglingLinkOtherwise,
            true,
        ))
        .await;
    }

    /// Under `Keep`, a walk fails where the two spellings hold links of one name with other
    /// target text, and replaces neither ([`assert_keep_merge_of_a_link`]).
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_walk_fails_on_two_links_with_other_targets() {
        if !spellings_coexist() {
            return;
        }
        in_execution(assert_keep_merge_of_a_link(LinkMeets::ALinkOtherwise, true)).await;
    }

    /// A target spelled in a third case, where the working tree holds the tracked file under the
    /// tree's spelling and under another of other content, is neither a missing file nor a
    /// deletion: under `Error` the stage fails on the case difference, and under `Keep` and
    /// `Rename` the merge of the two spellings meets a file of other content and fails. Each
    /// stages nothing and changes nothing on disk, walked or not.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_third_spelling_of_a_file_held_under_two_stages_no_deletion() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Assets/Rock.mesh", "held")];
            let on_disk: Layout<'_> =
                &[("Assets/Rock.mesh", "held"), ("Assets/ROCK.MESH", "other")];
            let mut wrong = Vec::new();
            for case_change in CASE_OPTIONS {
                for scan in [false, true] {
                    let stage = stage_layout(
                        committed,
                        on_disk,
                        &["Assets/rock.mesh"],
                        case_change,
                        scan,
                        plain(),
                    )
                    .await;
                    if stage.staged
                        || stage.next != unchanged(committed)
                        || stage.before != stage.after
                    {
                        wrong.push(format!("{case_change:?}, scan {scan}: {stage:?}"));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A target spelled in a third case, where the working tree holds the tracked file under two
    /// spellings of the same content below the tree's spelling of its directory, and another
    /// spelling of the directory holding another file: under `Error` the stage fails and changes
    /// nothing; under `Keep` the other spelling of the directory is merged into the tree's, the
    /// duplicate file is dropped and nothing is staged; under `Rename` the tree's spelling of the
    /// directory is merged into the other, the file takes the spelling other than the tree's, the
    /// duplicate is dropped, and the file is staged as moved there. A dry run stages the same and
    /// moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_third_spelling_held_twice_below_one_spelling_of_its_directory() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("ASSETS/Rock.mesh", "held")];
            let on_disk: Layout<'_> = &[
                ("ASSETS/Rock.mesh", "held"),
                ("ASSETS/ROCK.MESH", "held"),
                ("Assets/Other.txt", "other"),
            ];
            for (case_change, outcome) in [
                (stage::StageCaseChange::Error, None),
                (
                    stage::StageCaseChange::Keep,
                    Some((
                        unchanged(committed),
                        &[("ASSETS/Other.txt", "other"), ("ASSETS/Rock.mesh", "held")][..],
                    )),
                ),
                (
                    stage::StageCaseChange::Rename,
                    Some((
                        layout_of(&[("Assets/ROCK.MESH", "R")]),
                        &[("Assets/Other.txt", "other"), ("Assets/ROCK.MESH", "held")][..],
                    )),
                ),
            ] {
                let stage = dry_run_matches_stage(
                    committed,
                    on_disk,
                    &["assets/rock.mesh"],
                    case_change,
                    true,
                )
                .await;
                match outcome {
                    None => {
                        assert!(!stage.staged, "{case_change:?}: {stage:?}");
                        assert_eq!(stage.before, stage.after, "{case_change:?}");
                    }
                    Some((tree, disk)) => {
                        assert!(stage.staged, "{case_change:?}: {stage:?}");
                        assert_eq!(stage.tree, tree, "{case_change:?}");
                        assert_eq!(
                            files_on_disk(&stage),
                            expected_on_disk(disk),
                            "{case_change:?}"
                        );
                    }
                }
            }
        })
        .await;
    }

    /// A directory target spelled in a third case, where the working tree holds the tracked
    /// directory under the tree's spelling and under another holding a new file: under `Error`
    /// the stage fails and changes nothing; under `Keep` the other spelling is merged into the
    /// tree's and the new file is staged below it; under `Rename` the tree's spelling is merged
    /// into the other, which the tree takes, and the new file is staged below it. A dry run stages
    /// the same and moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_third_spelling_of_a_directory_held_under_two_stages_no_deletion() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "a")];
            let on_disk: Layout<'_> = &[("Dir_Net/A.txt", "a"), ("Dir_net/C.txt", "c")];
            for (case_change, outcome) in [
                (stage::StageCaseChange::Error, None),
                (
                    stage::StageCaseChange::Keep,
                    Some((
                        layout_of(&[("Dir_Net/A.txt", "-"), ("Dir_Net/C.txt", "A")]),
                        &[("Dir_Net/A.txt", "a"), ("Dir_Net/C.txt", "c")][..],
                    )),
                ),
                (
                    stage::StageCaseChange::Rename,
                    Some((
                        layout_of(&[("Dir_net/A.txt", "-"), ("Dir_net/C.txt", "A")]),
                        &[("Dir_net/A.txt", "a"), ("Dir_net/C.txt", "c")][..],
                    )),
                ),
            ] {
                let stage =
                    dry_run_matches_stage(committed, on_disk, &["DIR_NET"], case_change, true)
                        .await;
                match outcome {
                    None => {
                        assert!(!stage.staged, "{case_change:?}: {stage:?}");
                        assert_eq!(stage.before, stage.after, "{case_change:?}");
                    }
                    Some((tree, disk)) => {
                        assert!(stage.staged, "{case_change:?}: {stage:?}");
                        assert_eq!(stage.tree, tree, "{case_change:?}");
                        assert_eq!(
                            files_on_disk(&stage),
                            expected_on_disk(disk),
                            "{case_change:?}"
                        );
                    }
                }
            }
        })
        .await;
    }

    /// A target spelled in a third case, where the working tree holds the tracked file under the
    /// tree's spelling and under another with the same content: under `Keep` the other is merged
    /// into the tree's and nothing is staged, under `Rename` the tree takes the other spelling and
    /// the tree's is merged into it, and under `Error` the stage fails. A dry run stages what the
    /// stage does and moves nothing, and a forced stage stages no deletion.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_third_spelling_of_a_file_held_alike_under_two_follows_the_case_option() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Assets/Rock.mesh", "held")];
            let on_disk: Layout<'_> = &[("Assets/Rock.mesh", "held"), ("Assets/ROCK.MESH", "held")];
            for (case_change, staged, tree, disk) in [
                (
                    stage::StageCaseChange::Error,
                    false,
                    unchanged(committed),
                    on_disk,
                ),
                (
                    stage::StageCaseChange::Keep,
                    true,
                    unchanged(committed),
                    &[("Assets/Rock.mesh", "held")][..],
                ),
                (
                    stage::StageCaseChange::Rename,
                    true,
                    layout_of(&[("Assets/ROCK.MESH", "R")]),
                    &[("Assets/ROCK.MESH", "held")][..],
                ),
            ] {
                let stage = dry_run_matches_stage(
                    committed,
                    on_disk,
                    &["Assets/rock.mesh"],
                    case_change,
                    true,
                )
                .await;
                assert_eq!(stage.staged, staged, "{case_change:?}: {stage:?}");
                if staged {
                    assert_eq!(stage.tree, tree, "{case_change:?}");
                } else {
                    assert_eq!(stage.next, tree, "{case_change:?}");
                }
                assert_eq!(
                    files_on_disk(&stage),
                    expected_on_disk(disk),
                    "{case_change:?}"
                );
                let forced_stage = stage_layout(
                    committed,
                    on_disk,
                    &["Assets/rock.mesh"],
                    case_change,
                    true,
                    forced(),
                )
                .await;
                assert!(
                    !forced_stage.tree.iter().any(|(_, action)| *action == "D"),
                    "{case_change:?}, forced: {forced_stage:?}"
                );
            }
        })
        .await;
    }

    /// A target spelled in a third case, where the working tree holds the file under two other
    /// spellings and neither is the tree's, is ambiguous: under every case option the stage
    /// fails, as a dry run too, and stages and moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_spelling_held_under_two_others_than_the_trees_fails() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Assets/Rock.mesh", "held")];
            let on_disk: Layout<'_> = &[("Assets/ROCK.MESH", "held"), ("Assets/rOCK.mesh", "held")];
            for case_change in CASE_OPTIONS {
                for globals in [plain(), forced(), dry_run()] {
                    let stage = stage_layout(
                        committed,
                        on_disk,
                        &["Assets/rock.mesh"],
                        case_change,
                        true,
                        globals.clone(),
                    )
                    .await;
                    let label = format!(
                        "{case_change:?}, force {}, dry run {}",
                        globals.force, globals.dry_run
                    );
                    assert!(!stage.staged, "{label}: {stage:?}");
                    assert_eq!(stage.before, stage.after, "{label}");
                    assert_eq!(stage.next, unchanged(committed), "{label}");
                }
            }
        })
        .await;
    }

    /// A new file given by the tree's spelling of its directory, held below another spelling of
    /// it: under `Rename` the tree takes the other spelling, the tree's merged into it, with the
    /// file staged as added below it; under `Keep` a dry run stages what the stage does and moves
    /// nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_file_given_by_the_trees_spelling_follows_the_case_option_as_a_dry_run() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "a")];
            let on_disk: Layout<'_> = &[("Dir_Net/A.txt", "a"), ("Dir_net/C.txt", "c")];
            for (case_change, tree, disk) in [
                (
                    stage::StageCaseChange::Keep,
                    layout_of(&[("Dir_Net/A.txt", "-"), ("Dir_Net/C.txt", "A")]),
                    &[("Dir_Net/A.txt", "a"), ("Dir_Net/C.txt", "c")],
                ),
                (
                    stage::StageCaseChange::Rename,
                    layout_of(&[("Dir_net/A.txt", "-"), ("Dir_net/C.txt", "A")]),
                    &[("Dir_net/A.txt", "a"), ("Dir_net/C.txt", "c")],
                ),
            ] {
                let stage = dry_run_matches_stage(
                    committed,
                    on_disk,
                    &["Dir_Net/C.txt"],
                    case_change,
                    true,
                )
                .await;
                assert!(stage.staged, "{case_change:?}: {stage:?}");
                assert_eq!(stage.tree, tree, "{case_change:?}");
                assert_eq!(
                    files_on_disk(&stage),
                    expected_on_disk(disk),
                    "{case_change:?}"
                );
            }
        })
        .await;
    }

    /// Under `Error`, targets spelling a directory in two cases, where the working tree holds
    /// both, fail the stage, forced or not, and change nothing on disk or staged.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_error_case_of_targets_spelling_a_directory_two_ways_fails() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "a")];
            let on_disk: Layout<'_> = &[("Dir_Net/A.txt", "a changed"), ("Dir_net/C.txt", "c")];
            for globals in [plain(), forced(), dry_run()] {
                let stage = stage_layout(
                    committed,
                    on_disk,
                    &["Dir_Net/A.txt", "Dir_net/C.txt"],
                    stage::StageCaseChange::Error,
                    true,
                    globals.clone(),
                )
                .await;
                let label = format!("force {}, dry run {}", globals.force, globals.dry_run);
                assert!(!stage.staged, "{label}: {stage:?}");
                assert_eq!(stage.before, stage.after, "{label}");
                assert_eq!(stage.next, unchanged(committed), "{label}");
            }
        })
        .await;
    }

    /// Under `Rename`, targets spelling a directory in two cases, where the working tree holds
    /// both, lose no file: the stage succeeds, forced or not, with every file given staged under
    /// one spelling of the directory.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_rename_case_of_targets_spelling_a_directory_two_ways_loses_no_file() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "a")];
            let on_disk: Layout<'_> = &[("Dir_Net/A.txt", "a changed"), ("Dir_net/C.txt", "c")];
            for globals in [plain(), forced()] {
                let stage = stage_layout(
                    committed,
                    on_disk,
                    &["Dir_Net/A.txt", "Dir_net/C.txt"],
                    stage::StageCaseChange::Rename,
                    true,
                    globals.clone(),
                )
                .await;
                assert!(stage.staged, "force {}: {stage:?}", globals.force);
                for name in ["a.txt", "c.txt"] {
                    assert!(
                        stage
                            .tree
                            .iter()
                            .any(|(path, _)| path.to_lowercase() == format!("dir_net/{name}")),
                        "{name}, force {}: {stage:?}",
                        globals.force
                    );
                }
            }
        })
        .await;
    }

    /// A name that is not text on this platform.
    #[cfg(unix)]
    fn untextual_name() -> std::ffi::OsString {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(b"bin\xff".to_vec())
    }

    /// Whether the file system the tests stage on takes [`untextual_name`] as a name. One that
    /// stores names as UTF-8 only, as APFS does, refuses it.
    #[cfg(unix)]
    fn untextual_names_stored() -> bool {
        #[allow(clippy::disallowed_methods)]
        std::fs::write(generate_tempdir().path().join(untextual_name()), b"").is_ok()
    }

    /// Under `Keep`, three spellings of one directory, the tree's and two others, are merged into
    /// the tree's, whether the walk lists them or targets give each, and every file is staged
    /// below the tree's spelling; a dry run stages the same and moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_merges_three_spellings_of_a_directory() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir/A.txt", "a")];
            let on_disk: Layout<'_> = &[("Dir/A.txt", "a"), ("dir/B.txt", "b"), ("DIR/C.txt", "c")];
            for given in [&[""][..], &["Dir/A.txt", "dir/B.txt", "DIR/C.txt"]] {
                let stage = dry_run_matches_stage(
                    committed,
                    on_disk,
                    given,
                    stage::StageCaseChange::Keep,
                    true,
                )
                .await;
                assert!(stage.staged, "{given:?}: {stage:?}");
                assert_eq!(
                    files_on_disk(&stage),
                    expected_on_disk(&[("Dir/A.txt", "a"), ("Dir/B.txt", "b"), ("Dir/C.txt", "c")]),
                    "{given:?}"
                );
                assert_eq!(
                    stage.tree,
                    layout_of(&[("Dir/A.txt", "-"), ("Dir/B.txt", "A"), ("Dir/C.txt", "A")]),
                    "{given:?}"
                );
            }
        })
        .await;
    }

    /// Under `Keep`, two spellings that differ at several levels of one path, the tree's
    /// `A/b/C` and the working tree's `a/B/c`, are renamed level by level to the tree's, for a
    /// file in the final directory given as a target, from the root, and with the tree's
    /// spelling also on disk holding the tracked file; a dry run stages the same.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_respells_several_levels_of_one_path() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("A/b/C/f.txt", "f")];
            let respelled: Layout<'_> = &[("a/B/c/f.txt", "f changed"), ("a/B/c/g.txt", "g")];
            let beside: Layout<'_> = &[("A/b/C/f.txt", "f"), ("a/B/c/g.txt", "g")];
            for (on_disk, given) in [
                (respelled, &["a/B/c/f.txt", "a/B/c/g.txt"][..]),
                (respelled, &[""]),
                (beside, &["A/b/C/f.txt", "a/B/c/g.txt"]),
                (beside, &[""]),
            ] {
                let stage = dry_run_matches_stage(
                    committed,
                    on_disk,
                    given,
                    stage::StageCaseChange::Keep,
                    true,
                )
                .await;
                assert!(stage.staged, "{given:?}: {stage:?}");
                let changed = on_disk.len() == 2 && on_disk[0].1 == "f changed";
                assert_eq!(
                    files_on_disk(&stage),
                    expected_on_disk(&[
                        ("A/b/C/f.txt", if changed { "f changed" } else { "f" }),
                        ("A/b/C/g.txt", "g")
                    ]),
                    "{given:?}"
                );
                assert_eq!(
                    stage.tree,
                    layout_of(&[
                        ("A/b/C/f.txt", if changed { "M" } else { "-" }),
                        ("A/b/C/g.txt", "A")
                    ]),
                    "{given:?}"
                );
            }
        })
        .await;
    }

    /// Under `Keep`, names whose lowercase and uppercase forms differ in byte length or map one
    /// to many, spelled in the working tree in another case than the tree's, are renamed to the
    /// tree's spelling, for a directory and for a file, and every file is staged under it.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_respells_names_beyond_ascii() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            // The tree's spelling, and the working tree's.
            for (tree_name, disk_name) in [
                ("İstanbul", "i\u{307}stanbul"),
                ("ẞtraße", "ßtraße"),
                ("ǅemal", "ǆemal"),
                ("Kelvin\u{212a}", "Kelvink"),
            ] {
                let tree_file = format!("{tree_name}/{tree_name}.txt");
                let committed: Layout<'_> = &[(tree_file.as_str(), "a")];
                let disk_file = format!("{disk_name}/{disk_name}.txt");
                let disk_new = format!("{disk_name}/new.txt");
                let on_disk: Layout<'_> =
                    &[(disk_file.as_str(), "a changed"), (disk_new.as_str(), "n")];
                let tree_new = format!("{tree_name}/new.txt");
                for given in [&[""][..], &[disk_file.as_str(), disk_new.as_str()]] {
                    let stage = dry_run_matches_stage(
                        committed,
                        on_disk,
                        given,
                        stage::StageCaseChange::Keep,
                        true,
                    )
                    .await;
                    assert!(stage.staged, "{tree_name}, {given:?}: {stage:?}");
                    assert_eq!(
                        files_on_disk(&stage),
                        expected_on_disk(&[
                            (tree_file.as_str(), "a changed"),
                            (tree_new.as_str(), "n")
                        ]),
                        "{tree_name}, {given:?}"
                    );
                    assert_eq!(
                        stage.tree,
                        layout_of(&[(tree_file.as_str(), "M"), (tree_new.as_str(), "A")]),
                        "{tree_name}, {given:?}"
                    );
                }
            }
        })
        .await;
    }

    /// Under `Keep`, two new spellings of a directory the tree holds nothing of, listed by a walk,
    /// are merged into the alphabetically last of them, `dir` over `Dir`, with every file staged
    /// below it, on every run; a dry run stages the same and moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_of_two_new_spellings_merges_them_into_the_last() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Other.txt", "o")];
            let on_disk: Layout<'_> = &[("Other.txt", "o"), ("Dir/a.txt", "a"), ("dir/b.txt", "b")];
            for run in 0..2 {
                let stage = dry_run_matches_stage(
                    committed,
                    on_disk,
                    &[""],
                    stage::StageCaseChange::Keep,
                    true,
                )
                .await;
                assert!(stage.staged, "run {run}: {stage:?}");
                assert_eq!(
                    stage.tree,
                    layout_of(&[("Other.txt", "-"), ("dir/a.txt", "A"), ("dir/b.txt", "A")]),
                    "run {run}"
                );
                assert_eq!(
                    files_on_disk(&stage),
                    expected_on_disk(&[("Other.txt", "o"), ("dir/a.txt", "a"), ("dir/b.txt", "b")]),
                    "run {run}"
                );
            }
        })
        .await;
    }

    /// A file under another spelling of the name of a tracked directory, and a directory under
    /// another spelling of a tracked file, beside the tracked one: under every case option the
    /// stage fails, whether a walk lists the two or the other spelling is given, as a dry run, a
    /// stage and a forced stage, and changes nothing on disk or staged. So does a walk listing an
    /// untracked file and directory so spelled. Neither can be merged into the other, and the tree
    /// cannot hold both.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_fails_on_a_file_and_a_directory_spelled_apart() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let directory_tracked: (Layout<'_>, Layout<'_>, &[&[&str]]) = (
                &[("Data/x.txt", "x")],
                &[("Data/x.txt", "x"), ("data", "file")],
                &[&[""], &["data"]],
            );
            let file_tracked: (Layout<'_>, Layout<'_>, &[&[&str]]) = (
                &[("Data", "file")],
                &[("Data", "file"), ("data/x.txt", "x")],
                &[&[""], &["data/x.txt"]],
            );
            let untracked: (Layout<'_>, Layout<'_>, &[&[&str]]) = (
                &[("Other.txt", "o")],
                &[("Other.txt", "o"), ("Data/x.txt", "x"), ("data", "file")],
                &[&[""]],
            );
            let mut wrong = Vec::new();
            for (committed, on_disk, givens) in [directory_tracked, file_tracked, untracked] {
                for case_change in [
                    stage::StageCaseChange::Error,
                    stage::StageCaseChange::Keep,
                    stage::StageCaseChange::Rename,
                ] {
                    for &given in givens {
                        for globals in [plain(), dry_run(), forced()] {
                            let stage = stage_layout(
                                committed,
                                on_disk,
                                given,
                                case_change,
                                true,
                                globals.clone(),
                            )
                            .await;
                            if stage.staged
                                || stage.before != stage.after
                                || stage.next != unchanged(committed)
                            {
                                wrong.push(format!(
                                    "{committed:?}, {case_change:?}, {given:?}, force {}, dry run {}: staged {} {:?}",
                                    globals.force, globals.dry_run, stage.staged, stage.tree
                                ));
                            }
                        }
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// Under `Keep`, an empty directory under another spelling of a tracked one is merged away,
    /// whether the walk lists it or it is given beside a file of the tracked one.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_merges_an_empty_other_spelling_away() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "a")];
            let on_disk: Layout<'_> = &[("Dir_Net/A.txt", "a"), ("Dir_net/", "")];
            for given in [&[""][..], &["Dir_Net/A.txt", "Dir_net"]] {
                let stage = dry_run_matches_stage(
                    committed,
                    on_disk,
                    given,
                    stage::StageCaseChange::Keep,
                    true,
                )
                .await;
                assert!(stage.staged, "{given:?}: {stage:?}");
                assert_eq!(
                    stage.on_disk(),
                    [
                        ("Dir_Net/".to_string(), String::new()),
                        ("Dir_Net/A.txt".to_string(), "a".to_string())
                    ],
                    "{given:?}"
                );
                assert_eq!(stage.tree, unchanged(committed), "{given:?}");
            }
        })
        .await;
    }

    /// Under `Keep`, tracked files deleted from the tree's spelling of a directory while files
    /// stand under another spelling are staged as deleted, and the new files as added below the
    /// tree's spelling: with the tree's spelling gone from disk or still there, from the root
    /// and with each file given.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_stages_deletions_beside_another_spelling() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "a"), ("Dir_Net/B.txt", "b")];
            let gone: Layout<'_> = &[("Dir_Net/B.txt", "b"), ("Dir_net/C.txt", "c")];
            let respelled: Layout<'_> = &[("Dir_net/B.txt", "b"), ("Dir_net/C.txt", "c")];
            for on_disk in [gone, respelled] {
                for given in [&[""][..], &["Dir_Net/A.txt", "Dir_net/C.txt"]] {
                    let stage = dry_run_matches_stage(
                        committed,
                        on_disk,
                        given,
                        stage::StageCaseChange::Keep,
                        true,
                    )
                    .await;
                    let label = format!("{on_disk:?}, {given:?}");
                    assert!(stage.staged, "{label}: {stage:?}");
                    assert_eq!(
                        files_on_disk(&stage),
                        expected_on_disk(&[("Dir_Net/B.txt", "b"), ("Dir_Net/C.txt", "c")]),
                        "{label}"
                    );
                    assert_eq!(
                        stage.tree,
                        layout_of(&[
                            ("Dir_Net/A.txt", "D"),
                            ("Dir_Net/B.txt", "-"),
                            ("Dir_Net/C.txt", "A")
                        ]),
                        "{label}"
                    );
                }
            }
        })
        .await;
    }

    /// Under `Keep`, a merge of two spellings that fails on a file both hold with other content
    /// loses no content and stages nothing; once the conflicting file is removed, a second stage
    /// completes the merge and stages every file below the tree's spelling.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_recovers_from_a_refused_merge() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let (immutable_store, mutable_store, _) =
                test_store_create().await.expect("Failed to create stores");
            let fixture = test_repository_create(
                immutable_store,
                mutable_store,
                RepositoryId::from(uuid::Uuid::now_v7()),
            )
            .await;
            write_layout(&fixture.path, &[("Dir_Net/M.txt", "held")]);
            test_commit_tree(&fixture, "Initial").await;
            let mut on_disk = vec![("Dir_net/M.txt".to_string(), "other".to_string())];
            for name in ["a", "b", "c", "x", "y", "z"] {
                on_disk.push((format!("Dir_net/{name}.txt"), name.to_string()));
            }
            let layout: Vec<(&str, &str)> = on_disk
                .iter()
                .map(|(p, c)| (p.as_str(), c.as_str()))
                .collect();
            write_layout(&fixture.path, &layout);
            let keep = StageOptions {
                case_change: stage::StageCaseChange::Keep,
                scan: true,
                ..Default::default()
            };
            let root = || LoreArray::from_vec(vec![LoreString::from(&fixture.path)]);

            let first = file::stage::stage(
                fixture.repository.clone(),
                &fixture.write_token,
                root(),
                keep,
            )
            .await;
            assert!(first.is_err(), "the merge meets other content");
            let held = held_below(&fixture.path);
            let mut contents: Vec<&[u8]> = held.values().flatten().map(Vec::as_slice).collect();
            contents.sort();
            assert_eq!(
                contents,
                [&b"a"[..], b"b", b"c", b"held", b"other", b"x", b"y", b"z"],
                "no content is lost: {held:?}"
            );
            assert_eq!(
                next_layout(&fixture.repository).await,
                layout_of(&[("Dir_Net/M.txt", "-")])
            );

            std::fs::remove_file(fixture.path.join("Dir_net/M.txt")).expect("remove conflict");
            let second = file::stage::stage(
                fixture.repository.clone(),
                &fixture.write_token,
                root(),
                keep,
            )
            .await
            .expect("the second stage completes the merge");
            let mut expected = vec![("Dir_Net/M.txt", "-")];
            let names: Vec<String> = ["a", "b", "c", "x", "y", "z"]
                .iter()
                .map(|name| format!("Dir_Net/{name}.txt"))
                .collect();
            expected.extend(names.iter().map(|name| (name.as_str(), "A")));
            assert_eq!(
                staged_layout(&fixture.repository, second).await,
                layout_of(&expected)
            );
            assert_eq!(names_folding_to(&fixture.path, "dir_net"), ["Dir_Net"]);
        })
        .await;
    }

    /// Under `Keep`, more files given under another spelling of a tracked directory than a stage
    /// walks at once are each staged below the tree's spelling, and the other spelling is merged
    /// away.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_of_many_targets_under_another_spelling() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let count = lore_revision::MAX_CONCURRENT_TREE_TASKS + 10;
            let names: Vec<String> = (0..count).map(|index| format!("f{index:04}.txt")).collect();
            let mut on_disk: Vec<(String, &str)> = vec![("Dir_Net/A.txt".to_string(), "a")];
            on_disk.extend(names.iter().map(|name| (format!("Dir_net/{name}"), "n")));
            let on_disk: Vec<(&str, &str)> =
                on_disk.iter().map(|(p, c)| (p.as_str(), *c)).collect();
            let mut given: Vec<String> = vec!["Dir_Net/A.txt".to_string()];
            given.extend(names.iter().map(|name| format!("Dir_net/{name}")));
            let given: Vec<&str> = given.iter().map(String::as_str).collect();
            let stage = stage_layout(
                &[("Dir_Net/A.txt", "a")],
                &on_disk,
                &given,
                stage::StageCaseChange::Keep,
                false,
                plain(),
            )
            .await;
            assert!(stage.staged);
            let mut expected = vec![("Dir_Net/A.txt".to_string(), "-")];
            expected.extend(names.iter().map(|name| (format!("Dir_Net/{name}"), "A")));
            expected.sort();
            assert_eq!(stage.tree, expected);
            assert!(
                !stage.after.contains_key("Dir_net"),
                "the other spelling is merged away"
            );
        })
        .await;
    }

    /// Under `Keep`, a directory given by another spelling than the tree's, where the working
    /// tree holds both, alone or together with a file below the tree's spelling that it covers,
    /// is merged into the tree's spelling and walked there.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_of_the_other_spelling_given_as_a_directory() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "a")];
            let on_disk: Layout<'_> = &[("Dir_Net/A.txt", "a changed"), ("Dir_net/C.txt", "c")];
            for given in [&["Dir_net"][..], &["Dir_net", "Dir_Net/A.txt"]] {
                let stage = dry_run_matches_stage(
                    committed,
                    on_disk,
                    given,
                    stage::StageCaseChange::Keep,
                    true,
                )
                .await;
                assert!(stage.staged, "{given:?}: {stage:?}");
                assert_eq!(
                    files_on_disk(&stage),
                    expected_on_disk(&[("Dir_Net/A.txt", "a changed"), ("Dir_Net/C.txt", "c")]),
                    "{given:?}"
                );
                assert_eq!(
                    stage.tree,
                    layout_of(&[("Dir_Net/A.txt", "M"), ("Dir_Net/C.txt", "A")]),
                    "{given:?}"
                );
            }
        })
        .await;
    }

    /// Under `Keep`, the two spellings of a directory staged in two calls, the tree's first and
    /// the other second, with an unstage or a commit between them or neither, end with every
    /// file staged below the tree's spelling and the other spelling merged away.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_of_two_spellings_staged_in_two_calls() {
        if !spellings_coexist() {
            return;
        }
        for between in ["nothing", "unstage", "commit"] {
            in_execution(async move {
                let (immutable_store, mutable_store, _) =
                    test_store_create().await.expect("Failed to create stores");
                let fixture = test_repository_create(
                    immutable_store,
                    mutable_store,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                )
                .await;
                write_layout(&fixture.path, &[("Dir_Net/A.txt", "a")]);
                test_commit_tree(&fixture, "Initial").await;
                write_layout(
                    &fixture.path,
                    &[("Dir_Net/A.txt", "a changed"), ("Dir_net/C.txt", "c")],
                );
                let keep = StageOptions {
                    case_change: stage::StageCaseChange::Keep,
                    ..Default::default()
                };
                let given = |name: &str| {
                    LoreArray::from_vec(vec![LoreString::from(&fixture.path.join(name))])
                };
                file::stage::stage(
                    fixture.repository.clone(),
                    &fixture.write_token,
                    given("Dir_Net/A.txt"),
                    keep,
                )
                .await
                .expect("stage the tree's spelling");
                match between {
                    "unstage" => {
                        lore_revision::file::unstage::unstage(
                            fixture.repository.clone(),
                            &fixture.write_token,
                            given("Dir_Net/A.txt"),
                            lore_revision::file::unstage::UnstageOptions::default(),
                        )
                        .await
                        .expect("unstage");
                    }
                    "commit" => {
                        test_commit(&fixture, "Between").await;
                    }
                    _ => {}
                }
                let signature = file::stage::stage(
                    fixture.repository.clone(),
                    &fixture.write_token,
                    given("Dir_net/C.txt"),
                    keep,
                )
                .await
                .expect("stage the other spelling");
                assert_eq!(
                    files_on_disk_of(&fixture.path),
                    expected_on_disk(&[("Dir_Net/A.txt", "a changed"), ("Dir_Net/C.txt", "c")]),
                    "{between}"
                );
                let a = if between == "nothing" { "M" } else { "-" };
                assert_eq!(
                    staged_layout(&fixture.repository, signature).await,
                    layout_of(&[("Dir_Net/A.txt", a), ("Dir_Net/C.txt", "A")]),
                    "{between}"
                );
            })
            .await;
        }
    }

    /// The files below `root` with their content as text, as [`files_on_disk`] lists them.
    fn files_on_disk_of(root: &std::path::Path) -> Vec<(String, String)> {
        let mut files: Vec<(String, String)> = held_below(root)
            .into_iter()
            .filter_map(|(path, content)| {
                content.map(|content| (path, String::from_utf8_lossy(&content).into_owned()))
            })
            .collect();
        files.sort();
        files
    }

    /// Under `Error`, a directory held under the tree's spelling and another, listed by a walk,
    /// fails the stage, forced or not and as a dry run, and changes nothing; so do two spellings
    /// of a directory the tree holds nothing of.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_error_case_walk_fails_on_two_spellings_of_a_directory() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let tracked: (Layout<'_>, Layout<'_>) = (
                &[("Dir_Net/A.txt", "a")],
                &[("Dir_Net/A.txt", "a"), ("Dir_net/C.txt", "c")],
            );
            let untracked: (Layout<'_>, Layout<'_>) = (
                &[("Other.txt", "o")],
                &[("Other.txt", "o"), ("Dir/a.txt", "a"), ("dir/b.txt", "b")],
            );
            let mut wrong = Vec::new();
            for (committed, on_disk) in [tracked, untracked] {
                for globals in [plain(), forced(), dry_run()] {
                    let stage = stage_layout(
                        committed,
                        on_disk,
                        &[""],
                        stage::StageCaseChange::Error,
                        true,
                        globals.clone(),
                    )
                    .await;
                    if stage.staged
                        || stage.before != stage.after
                        || stage.next != unchanged(committed)
                    {
                        wrong.push(format!(
                            "{committed:?}, force {}, dry run {}: {stage:?}",
                            globals.force, globals.dry_run
                        ));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A tracked directory replaced by two files under its spelling and another, reached by a
    /// walk or by either spelling as the target: with the same content, `Keep` merges the other
    /// into the tree's spelling and stages the directory as replaced by the file there, `Rename`
    /// merges the tree's spelling into the other and stages the file under it, and `Error` fails;
    /// with other content the stage fails under every case option. A stage that fails changes
    /// nothing. A dry run stages what the stage does and moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_two_file_spellings_replacing_a_tracked_directory_follows_the_case_option() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Data/x.txt", "x")];
            let alike: Layout<'_> = &[("Data", "file"), ("data", "file")];
            let apart: Layout<'_> = &[("Data", "file"), ("data", "other")];
            let mut wrong = Vec::new();
            for (on_disk, case_change) in [alike, apart]
                .into_iter()
                .flat_map(|on_disk| CASE_OPTIONS.map(|case_change| (on_disk, case_change)))
            {
                for given in [&[""][..], &["Data"], &["data"]] {
                    let stage =
                        dry_run_matches_stage(committed, on_disk, given, case_change, true).await;
                    let right = match (on_disk == alike, case_change) {
                        (true, stage::StageCaseChange::Keep) => {
                            stage.staged
                                && stage.tree == layout_of(&[("Data", "A"), ("Data/x.txt", "D")])
                                && files_on_disk(&stage) == expected_on_disk(&[("Data", "file")])
                        }
                        (true, stage::StageCaseChange::Rename) => {
                            stage.staged
                                && stage.tree == layout_of(&[("Data/x.txt", "D"), ("data", "A")])
                                && files_on_disk(&stage) == expected_on_disk(&[("data", "file")])
                        }
                        _ => {
                            !stage.staged
                                && stage.before == stage.after
                                && stage.next == unchanged(committed)
                        }
                    };
                    if !right {
                        wrong.push(format!(
                            "{:?} {case_change:?} {given:?}: {stage:?}",
                            on_disk[1].1
                        ));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A tracked directory replaced by a file under another spelling of its name, and a tracked
    /// file replaced by a directory so: `Error` fails and changes nothing, `Keep` stages the new
    /// kind under the tree's spelling and renames it on disk, and `Rename` stages it under the
    /// working tree's spelling. A dry run stages what the stage does and moves nothing, and a
    /// forced stage under `Error` and `Keep` does what the stage does.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_kind_change_together_with_a_case_change() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let directory_tracked: (Layout<'_>, Layout<'_>, &str, Layout<'_>) = (
                &[("Data/x.txt", "x")],
                &[("data", "file")],
                "data",
                &[("Data", "file")],
            );
            let file_tracked: (Layout<'_>, Layout<'_>, &str, Layout<'_>) = (
                &[("Data", "file")],
                &[("data/x.txt", "x")],
                "data/x.txt",
                &[("Data/x.txt", "x")],
            );
            let mut wrong = Vec::new();
            for (committed, on_disk, other, kept_as) in [directory_tracked, file_tracked] {
                for given in [&[""][..], &[other]] {
                    for globals in [plain(), forced()] {
                        let error = stage_layout(
                            committed,
                            on_disk,
                            given,
                            stage::StageCaseChange::Error,
                            true,
                            globals.clone(),
                        )
                        .await;
                        if error.staged || error.before != error.after {
                            wrong.push(format!(
                                "{committed:?}, Error, {given:?}, force {}: {:?}",
                                globals.force, error.tree
                            ));
                        }
                        let keep = if globals.force == 0 {
                            dry_run_matches_stage(
                                committed,
                                on_disk,
                                given,
                                stage::StageCaseChange::Keep,
                                true,
                            )
                            .await
                        } else {
                            stage_layout(
                                committed,
                                on_disk,
                                given,
                                stage::StageCaseChange::Keep,
                                true,
                                globals.clone(),
                            )
                            .await
                        };
                        if !keep.staged
                            || files_on_disk(&keep) != expected_on_disk(kept_as)
                            || !keep.tree.contains(&(kept_as[0].0.to_string(), "A"))
                            || keep.tree.iter().any(|(path, _)| path.starts_with("data"))
                        {
                            wrong.push(format!(
                                "{committed:?}, Keep, {given:?}, force {}: staged {} {:?}, on disk {:?}",
                                globals.force,
                                keep.staged,
                                keep.tree,
                                keep.after.keys().collect::<Vec<_>>()
                            ));
                        }
                    }
                    let rename = dry_run_matches_stage(
                        committed,
                        on_disk,
                        given,
                        stage::StageCaseChange::Rename,
                        true,
                    )
                    .await;
                    if !rename.staged
                        || rename.before != rename.after
                        || rename
                            .tree
                            .iter()
                            .any(|(path, action)| path.starts_with("Data") && *action != "D")
                        || !rename.tree.iter().any(|(path, _)| path.starts_with("data"))
                    {
                        wrong.push(format!(
                            "{committed:?}, Rename, {given:?}: staged {} {:?}",
                            rename.staged, rename.tree
                        ));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// Under `Rename`, a tracked directory the working tree spells in another case, holding more
    /// tracked files than a stage walks at once and a nested directory, is renamed in the tree:
    /// every file follows it, none is lost and none stays under the old spelling, and the
    /// directory is staged as moved. A dry run stages the same.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_rename_case_of_a_directory_with_many_children() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let count = lore_revision::MAX_CONCURRENT_TREE_TASKS + 10;
            let committed_paths: Vec<String> = (0..count)
                .map(|index| format!("Dir/f{index:04}.txt"))
                .chain(std::iter::once("Dir/Sub/deep.txt".to_string()))
                .collect();
            let committed: Vec<(&str, &str)> = committed_paths
                .iter()
                .map(|path| (path.as_str(), "c"))
                .collect();
            let disk_paths: Vec<String> = committed_paths
                .iter()
                .map(|path| format!("dir{}", &path[3..]))
                .collect();
            let on_disk: Vec<(&str, &str)> =
                disk_paths.iter().map(|path| (path.as_str(), "c")).collect();
            for given in [&[""][..], &["dir"]] {
                let stage = dry_run_matches_stage(
                    &committed,
                    &on_disk,
                    given,
                    stage::StageCaseChange::Rename,
                    true,
                )
                .await;
                assert!(stage.staged, "{given:?}");
                assert_eq!(
                    stage.before, stage.after,
                    "{given:?}: the file system keeps its spelling"
                );
                let mut expected: Vec<(String, &'static str)> =
                    disk_paths.iter().map(|path| (path.clone(), "-")).collect();
                expected.sort();
                assert_eq!(stage.tree, expected, "{given:?}");
            }
        })
        .await;
    }

    /// Stages from the root under `Rename` a tree holding `tree_spelling/A.txt` over a working tree
    /// holding `Dir_Net/A.txt` and `Dir_net/C.txt`, and checks that the spelling other than the
    /// tree's wins, as if the working tree held only it: the tree is renamed to it with both files
    /// below it, and the working tree is merged into it. A dry run stages the same and moves
    /// nothing.
    async fn assert_rename_takes_the_other_of_two_spellings(tree_spelling: &str, other: &str) {
        let tracked = format!("{tree_spelling}/A.txt");
        let committed: Layout<'_> = &[(tracked.as_str(), "a")];
        let on_disk: Layout<'_> = &[("Dir_Net/A.txt", "a"), ("Dir_net/C.txt", "c")];
        let stage = dry_run_matches_stage(
            committed,
            on_disk,
            &[""],
            stage::StageCaseChange::Rename,
            true,
        )
        .await;
        assert!(stage.staged, "{stage:?}");
        let (a, c) = (format!("{other}/A.txt"), format!("{other}/C.txt"));
        assert_eq!(
            stage.tree,
            layout_of(&[(a.as_str(), "-"), (c.as_str(), "A")])
        );
        assert_eq!(
            files_on_disk(&stage),
            expected_on_disk(&[(a.as_str(), "a"), (c.as_str(), "c")])
        );
    }

    /// Under `Rename`, a directory the working tree holds under the tree's spelling `Dir_Net` and
    /// under `Dir_net`, listed by a walk: the tree is renamed to `Dir_net`.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_rename_case_of_two_spellings_takes_the_other_where_it_sorts_last() {
        if !spellings_coexist() {
            return;
        }
        in_execution(assert_rename_takes_the_other_of_two_spellings(
            "Dir_Net", "Dir_net",
        ))
        .await;
    }

    /// Under `Rename`, a directory the working tree holds under the tree's spelling `Dir_net` and
    /// under `Dir_Net`, listed by a walk: the tree is renamed to `Dir_Net`, though the tree's
    /// spelling sorts last.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_rename_case_of_two_spellings_takes_the_other_where_the_trees_sorts_last() {
        if !spellings_coexist() {
            return;
        }
        in_execution(assert_rename_takes_the_other_of_two_spellings(
            "Dir_net", "Dir_Net",
        ))
        .await;
    }

    /// Under `Rename`, two new spellings of a directory the tree holds nothing of, listed by a
    /// walk: the tree takes the last of them in byte order, `dir` over `Dir`, with every file
    /// staged below it; a dry run stages the same and moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_rename_case_of_two_new_spellings_takes_the_last() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Other.txt", "o")];
            let on_disk: Layout<'_> = &[("Other.txt", "o"), ("Dir/a.txt", "a"), ("dir/b.txt", "b")];
            let stage = dry_run_matches_stage(
                committed,
                on_disk,
                &[""],
                stage::StageCaseChange::Rename,
                true,
            )
            .await;
            assert!(stage.staged, "{stage:?}");
            assert_eq!(
                stage.tree,
                layout_of(&[("Other.txt", "-"), ("dir/a.txt", "A"), ("dir/b.txt", "A")])
            );
            assert_eq!(
                files_on_disk(&stage),
                expected_on_disk(&[("Other.txt", "o"), ("dir/a.txt", "a"), ("dir/b.txt", "b")])
            );
        })
        .await;
    }

    /// Under `Rename`, targets spelling a tracked directory in two cases, where the working tree
    /// holds both: whichever spelling the tree holds, and whichever target sorts first, it is
    /// renamed to the other, the tree's spelling merged into it on disk, and every file given is
    /// staged below it; a dry run stages the same and moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_rename_case_of_targets_spelling_a_directory_two_ways_takes_the_other() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            for (tree_spelling, other) in [("Dir_Net", "Dir_net"), ("Dir_net", "Dir_Net")] {
                for (tracked_name, added_name) in [("A.txt", "C.txt"), ("C.txt", "A.txt")] {
                    let label = format!("{tree_spelling}/{tracked_name}");
                    let tracked = format!("{tree_spelling}/{tracked_name}");
                    let added = format!("{other}/{added_name}");
                    let committed: Layout<'_> = &[(tracked.as_str(), "t")];
                    let on_disk: Layout<'_> =
                        &[(tracked.as_str(), "t changed"), (added.as_str(), "n")];
                    let stage = dry_run_matches_stage(
                        committed,
                        on_disk,
                        &[tracked.as_str(), added.as_str()],
                        stage::StageCaseChange::Rename,
                        true,
                    )
                    .await;
                    assert!(stage.staged, "{label}: {stage:?}");
                    let renamed = format!("{other}/{tracked_name}");
                    assert_eq!(
                        stage.tree,
                        layout_of(&[(renamed.as_str(), "M"), (added.as_str(), "A")]),
                        "{label}"
                    );
                    assert_eq!(
                        files_on_disk(&stage),
                        expected_on_disk(&[(renamed.as_str(), "t changed"), (added.as_str(), "n")]),
                        "{label}"
                    );
                }
            }
        })
        .await;
    }

    /// Targets spelling a tracked directory and one below it each in two cases, `A/b` and `a/B`,
    /// where the working tree holds both: under `Rename` the tree takes the other spelling at each
    /// level, `a/B`, every file given staged below it; under `Error` the stage fails and changes
    /// nothing. A dry run stages what the stage does and moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_targets_spelling_nested_directories_two_ways_follows_the_case_option() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("A/b/x.txt", "x")];
            let on_disk: Layout<'_> = &[("A/b/x.txt", "x changed"), ("a/B/y.txt", "y")];
            let given = &["A/b/x.txt", "a/B/y.txt"];
            let rename = dry_run_matches_stage(
                committed,
                on_disk,
                given,
                stage::StageCaseChange::Rename,
                true,
            )
            .await;
            assert!(rename.staged, "{rename:?}");
            assert_eq!(
                rename.tree,
                layout_of(&[("a/B/x.txt", "M"), ("a/B/y.txt", "A")])
            );
            assert_eq!(
                files_on_disk(&rename),
                expected_on_disk(&[("a/B/x.txt", "x changed"), ("a/B/y.txt", "y")])
            );
            for globals in [plain(), forced(), dry_run()] {
                let error = stage_layout(
                    committed,
                    on_disk,
                    given,
                    stage::StageCaseChange::Error,
                    true,
                    globals.clone(),
                )
                .await;
                assert!(!error.staged, "{error:?}");
                assert_eq!(error.before, error.after);
                assert_eq!(error.next, unchanged(committed));
            }
        })
        .await;
    }

    /// Targets spelling a tracked directory in two cases, `dir` and `Dir`, where the working tree
    /// holds only the tree's spelling `Dir`: under `Error` and `Rename` the stage succeeds with
    /// both files staged below `Dir`, and the working tree is left as it is.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_targets_spelling_a_directory_two_ways_held_once_stages_it_as_held() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir/a.txt", "a")];
            let on_disk: Layout<'_> = &[("Dir/a.txt", "a changed"), ("Dir/b.txt", "b")];
            for case_change in [
                stage::StageCaseChange::Error,
                stage::StageCaseChange::Rename,
            ] {
                let stage = dry_run_matches_stage(
                    committed,
                    on_disk,
                    &["dir/a.txt", "Dir/b.txt"],
                    case_change,
                    true,
                )
                .await;
                assert!(stage.staged, "{case_change:?}: {stage:?}");
                assert_eq!(
                    stage.tree,
                    layout_of(&[("Dir/a.txt", "M"), ("Dir/b.txt", "A")]),
                    "{case_change:?}"
                );
                assert_eq!(stage.before, stage.after, "{case_change:?}");
            }
        })
        .await;
    }

    /// Under `Rename`, targets spelling in two cases, `Dir` and `dir`, a directory the tree holds
    /// as `DIR`, where the working tree holds both: the tree takes the last in byte order, `dir`,
    /// the other merged into it on disk, with every file given staged below it; a dry run stages
    /// the same and moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_rename_case_of_targets_spelling_a_directory_two_ways_the_tree_spells_a_third() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("DIR/x.txt", "x")];
            let on_disk: Layout<'_> = &[("Dir/x.txt", "x changed"), ("dir/b.txt", "b")];
            let stage = dry_run_matches_stage(
                committed,
                on_disk,
                &["Dir/x.txt", "dir/b.txt"],
                stage::StageCaseChange::Rename,
                true,
            )
            .await;
            assert!(stage.staged, "{stage:?}");
            assert_eq!(
                stage.tree,
                layout_of(&[("dir/b.txt", "A"), ("dir/x.txt", "M")])
            );
            assert_eq!(
                files_on_disk(&stage),
                expected_on_disk(&[("dir/b.txt", "b"), ("dir/x.txt", "x changed")])
            );
        })
        .await;
    }

    /// Under `Rename`, a directory the working tree spells in another case, with a tracked file
    /// changed, one deleted and one added below it, stages the rename with each change below the
    /// new spelling, and leaves the file system as it is; a dry run stages the same.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_rename_case_together_with_changes_below() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> =
                &[("Dir/a.txt", "a"), ("Dir/b.txt", "b"), ("Dir/c.txt", "c")];
            let on_disk: Layout<'_> = &[
                ("dir/a.txt", "a changed"),
                ("dir/c.txt", "c"),
                ("dir/d.txt", "d"),
            ];
            for given in [
                &[""][..],
                &["dir"],
                &["dir/a.txt", "dir/b.txt", "dir/d.txt"],
            ] {
                let stage = dry_run_matches_stage(
                    committed,
                    on_disk,
                    given,
                    stage::StageCaseChange::Rename,
                    true,
                )
                .await;
                assert!(stage.staged, "{given:?}: {stage:?}");
                assert_eq!(stage.before, stage.after, "{given:?}");
                assert_eq!(
                    stage.tree,
                    layout_of(&[
                        ("dir/a.txt", "M"),
                        ("dir/b.txt", "D"),
                        ("dir/c.txt", "-"),
                        ("dir/d.txt", "A")
                    ]),
                    "{given:?}"
                );
            }
        })
        .await;
    }

    /// A repository of its own with `committed` committed and the working tree replaced with
    /// `on_disk`.
    async fn layout_repository(committed: Layout<'_>, on_disk: Layout<'_>) -> TestRepository {
        let (immutable_store, mutable_store, _) =
            test_store_create().await.expect("Failed to create stores");
        let fixture = test_repository_create(
            immutable_store,
            mutable_store,
            RepositoryId::from(uuid::Uuid::now_v7()),
        )
        .await;
        write_layout(&fixture.path, committed);
        test_commit_tree(&fixture, "Initial").await;
        clear_working_tree(&fixture.path);
        write_layout(&fixture.path, on_disk);
        fixture
    }

    /// A new file below another spelling of a tracked directory, marked dirty by the path it
    /// stands at, is staged by a stage of the root that reads the dirty marks: under `Keep`
    /// below the tree's spelling, the other spelling merged away; under `Rename` below the other
    /// spelling, the tree's merged into it; under `Error` the stage fails. None drops the file
    /// silently.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_file_marked_dirty_below_another_spelling_of_its_directory() {
        if !spellings_coexist() {
            return;
        }
        let mut wrong = Vec::new();
        for case_change in CASE_OPTIONS {
            let outcome = runtime()
                .spawn(LORE_CONTEXT.scope(setup_test_execution(), async move {
                    let fixture = layout_repository(
                        &[("Dir_Net/A.txt", "a")],
                        &[("Dir_Net/A.txt", "a"), ("Dir_net/C.txt", "c")],
                    )
                    .await;
                    file::dirty::dirty(
                        fixture.repository.clone(),
                        LoreArray::from_vec(vec![LoreString::from(
                            &fixture.path.join("Dir_net/C.txt"),
                        )]),
                    )
                    .await
                    .expect("mark the file dirty");
                    let staged = file::stage::stage(
                        fixture.repository.clone(),
                        &fixture.write_token,
                        LoreArray::from_vec(vec![LoreString::from(&fixture.path)]),
                        StageOptions {
                            case_change,
                            ..Default::default()
                        },
                    )
                    .await;
                    let tree = match &staged {
                        Ok(signature) => staged_layout(&fixture.repository, *signature).await,
                        Err(_) => Vec::new(),
                    };
                    (staged.is_ok(), tree, files_on_disk_of(&fixture.path))
                }))
                .await
                .expect("Test task failed");
            let right = match case_change {
                stage::StageCaseChange::Keep => {
                    outcome
                        == (
                            true,
                            layout_of(&[("Dir_Net/A.txt", "-"), ("Dir_Net/C.txt", "A")]),
                            expected_on_disk(&[("Dir_Net/A.txt", "a"), ("Dir_Net/C.txt", "c")]),
                        )
                }
                stage::StageCaseChange::Rename => {
                    outcome
                        == (
                            true,
                            layout_of(&[("Dir_net/A.txt", "-"), ("Dir_net/C.txt", "A")]),
                            expected_on_disk(&[("Dir_net/A.txt", "a"), ("Dir_net/C.txt", "c")]),
                        )
                }
                stage::StageCaseChange::Error => !outcome.0,
            };
            if !right {
                wrong.push(format!("{case_change:?}: {outcome:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// [`stage_layout`] of the root, reading the dirty marks rather than walking, once each of
    /// `marked` is created holding its own path and marked dirty; each of `deleted` is removed
    /// again after it is marked.
    async fn stage_marked_layout(
        committed: Layout<'_>,
        on_disk: Layout<'_>,
        marked: &[&str],
        deleted: &[&str],
        case_change: stage::StageCaseChange,
        globals: LoreGlobalArgs,
    ) -> CaseStage {
        let fixture = layout_repository(committed, on_disk).await;
        stage_marked_in(&fixture, &[""], marked, deleted, case_change, globals).await
    }

    /// [`stage_marked_layout`] in `fixture`, which the caller keeps, staging `given`, paths below
    /// the root (`""` the root itself), and marking nothing where `marked` is empty.
    async fn stage_marked_in(
        fixture: &TestRepository,
        given: &[&str],
        marked: &[&str],
        deleted: &[&str],
        case_change: stage::StageCaseChange,
        globals: LoreGlobalArgs,
    ) -> CaseStage {
        for path in marked {
            let path = fixture.path.join(path);
            if !path.exists() {
                std::fs::create_dir_all(path.parent().expect("a parent"))
                    .expect("Create directory failed");
                test_file_write(&path, path.to_string_lossy().as_bytes());
            }
        }
        if !marked.is_empty() {
            file::dirty::dirty(
                fixture.repository.clone(),
                LoreArray::from_vec(
                    marked
                        .iter()
                        .map(|path| LoreString::from(&fixture.path.join(path)))
                        .collect(),
                ),
            )
            .await
            .expect("mark the files dirty");
        }
        for path in deleted {
            #[allow(clippy::disallowed_methods)]
            std::fs::remove_file(fixture.path.join(path)).expect("remove a marked file");
        }
        let before = held_below(&fixture.path);
        let staged = LORE_CONTEXT
            .scope(
                test_execution_with(globals),
                file::stage::stage(
                    fixture.repository.clone(),
                    &fixture.write_token,
                    LoreArray::from_vec(
                        given
                            .iter()
                            .map(|name| {
                                LoreString::from(&if name.is_empty() {
                                    fixture.path.clone()
                                } else {
                                    fixture.path.join(name)
                                })
                            })
                            .collect(),
                    ),
                    StageOptions {
                        case_change,
                        ..Default::default()
                    },
                ),
            )
            .await;
        let tree = match &staged {
            Ok(signature) => staged_layout(&fixture.repository, *signature).await,
            Err(_) => Vec::new(),
        };
        CaseStage {
            staged: staged.is_ok(),
            error: staged.err(),
            tree,
            next: next_layout(&fixture.repository).await,
            before,
            after: held_below(&fixture.path),
        }
    }

    /// Stages the tracked file `file` below `directory`, which the working tree holds without it,
    /// beside another spelling `other` of the directory holding it with changed content, given as a
    /// target and marked dirty, each as a dry run and for real, and checks the decided outcome:
    /// under `Keep` the other spelling is merged into the tree's and the file is staged as
    /// modified; under `Rename` the tree's spelling is merged into the other, which the tree takes,
    /// and the file is staged as modified there; under `Error` the stage fails and changes
    /// nothing. Each dry run stages what the stage does and moves nothing. `committed` holds the
    /// file, and `on_disk` the working tree.
    async fn assert_a_tracked_file_below_another_spelling(
        committed: Layout<'_>,
        on_disk: Layout<'_>,
        tracked: &str,
        respelled: &str,
    ) {
        let mut wrong = Vec::new();
        for case_change in CASE_OPTIONS {
            let given =
                dry_run_matches_stage(committed, on_disk, &[tracked], case_change, false).await;
            let dry = stage_marked_layout(
                committed,
                on_disk,
                &[tracked],
                &[tracked],
                case_change,
                dry_run(),
            )
            .await;
            let marked = stage_marked_layout(
                committed,
                on_disk,
                &[tracked],
                &[tracked],
                case_change,
                plain(),
            )
            .await;
            if dry.before != dry.after || (dry.staged, &dry.tree) != (marked.staged, &marked.tree) {
                wrong.push(format!(
                    "{case_change:?}: dry run {dry:?}, marked {marked:?}"
                ));
            }
            let at = match case_change {
                stage::StageCaseChange::Keep => Some(tracked),
                stage::StageCaseChange::Rename => Some(respelled),
                stage::StageCaseChange::Error => None,
            };
            for (route, stage) in [("given", &given), ("marked", &marked)] {
                let right = match at {
                    None => !stage.staged && stage.before == stage.after,
                    Some(at) => {
                        stage.staged
                            && stage
                                .tree
                                .iter()
                                .any(|(path, action)| path == at && *action == "M")
                            && !stage.tree.iter().any(|(_, action)| *action == "D")
                            && stage.on_disk().iter().any(|(path, _)| path == at)
                    }
                };
                if !right {
                    wrong.push(format!("{case_change:?}, {route}: {stage:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A tracked file the working tree holds below another spelling of its directory, while the
    /// tree's spelling of the directory is there without it, is staged as the file it is under
    /// every case option that admits it, by target and by dirty mark, as a dry run too
    /// ([`assert_a_tracked_file_below_another_spelling`]): it is not staged as deleted.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_tracked_file_below_another_spelling_of_its_directory() {
        if !spellings_coexist() {
            return;
        }
        in_execution(assert_a_tracked_file_below_another_spelling(
            &[("Dir_Net/A.txt", "a")],
            &[("Dir_Net/B.txt", "b"), ("Dir_net/A.txt", "a changed")],
            "Dir_Net/A.txt",
            "Dir_net/A.txt",
        ))
        .await;
    }

    /// [`stage_of_a_tracked_file_below_another_spelling_of_its_directory`] two levels further
    /// down.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_tracked_file_below_another_spelling_of_a_deeper_directory() {
        if !spellings_coexist() {
            return;
        }
        in_execution(assert_a_tracked_file_below_another_spelling(
            &[("Top/Mid/Dir_Net/A.txt", "a")],
            &[
                ("Top/Mid/Dir_Net/B.txt", "b"),
                ("Top/Mid/Dir_net/A.txt", "a changed"),
            ],
            "Top/Mid/Dir_Net/A.txt",
            "Top/Mid/Dir_net/A.txt",
        ))
        .await;
    }

    /// A tracked file the working tree holds nowhere, its directory held under no other spelling,
    /// is staged as deleted under every case option, given as a target or marked dirty.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_deleted_file_with_no_other_spelling_stages_its_deletion() {
        in_execution(async {
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "a"), ("Dir_Net/B.txt", "b")];
            let on_disk: Layout<'_> = &[("Dir_Net/B.txt", "b")];
            let deleted = layout_of(&[("Dir_Net/A.txt", "D"), ("Dir_Net/B.txt", "-")]);
            let mut wrong = Vec::new();
            for case_change in CASE_OPTIONS {
                let given = stage_layout(
                    committed,
                    on_disk,
                    &["Dir_Net/A.txt"],
                    case_change,
                    false,
                    plain(),
                )
                .await;
                let marked = stage_marked_layout(
                    committed,
                    on_disk,
                    &["Dir_Net/A.txt"],
                    &["Dir_Net/A.txt"],
                    case_change,
                    plain(),
                )
                .await;
                for (route, stage) in [("given", &given), ("marked", &marked)] {
                    if !stage.staged || stage.tree != deleted {
                        wrong.push(format!("{case_change:?}, {route}: {stage:?}"));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A tracked file two directories deep, given as a target where the working tree holds
    /// neither directory, is staged as deleted under every case option: a directory the working
    /// tree does not hold holds no other spelling of the one below it.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_file_deleted_with_its_directories_stages_its_deletion() {
        in_execution(async {
            let committed: Layout<'_> = &[("Gone/Sub/A.txt", "a"), ("Kept.txt", "k")];
            let on_disk: Layout<'_> = &[("Kept.txt", "k")];
            let deleted = layout_of(&[("Gone/Sub/A.txt", "D"), ("Kept.txt", "-")]);
            let mut wrong = Vec::new();
            for case_change in CASE_OPTIONS {
                let stage = stage_layout(
                    committed,
                    on_disk,
                    &["Gone/Sub/A.txt"],
                    case_change,
                    false,
                    plain(),
                )
                .await;
                if !stage.staged || stage.tree != deleted {
                    wrong.push(format!("{case_change:?}: {stage:?}"));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// Files marked added in a tracked directory, removed since with the directory, are dropped by
    /// a stage of them under every case option: a directory the working tree does not hold holds
    /// no other spelling of them.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_added_files_removed_with_their_directory_drops_them() {
        in_execution(async {
            let committed: Layout<'_> = &[("Gone/A.txt", "a"), ("Kept.txt", "k")];
            let mut wrong = Vec::new();
            for case_change in CASE_OPTIONS {
                let fixture = layout_repository(committed, committed).await;
                let added = ["Gone/new1.txt", "Gone/new2.txt"];
                for path in added {
                    test_file_write(&fixture.path.join(path), b"new");
                }
                file::dirty::dirty(
                    fixture.repository.clone(),
                    LoreArray::from_vec(
                        added
                            .iter()
                            .map(|path| LoreString::from(&fixture.path.join(path)))
                            .collect(),
                    ),
                )
                .await
                .expect("mark the files dirty");
                #[allow(clippy::disallowed_methods)]
                std::fs::remove_dir_all(fixture.path.join("Gone")).expect("remove the directory");
                let staged = file::stage::stage(
                    fixture.repository.clone(),
                    &fixture.write_token,
                    LoreArray::from_vec(
                        added
                            .iter()
                            .map(|path| LoreString::from(&fixture.path.join(path)))
                            .collect(),
                    ),
                    StageOptions {
                        case_change,
                        ..Default::default()
                    },
                )
                .await;
                let next = next_layout(&fixture.repository).await;
                if staged.is_err() || next != unchanged(committed) {
                    wrong.push(format!("{case_change:?}: {staged:?}, {next:?}"));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// Under `Keep`, many tracked files given as targets by the tree's spelling of their directory,
    /// which the working tree holds without them beside another spelling holding them, are all
    /// staged below the tree's spelling, the other spelling merged away: the walks below the
    /// directory the targets share find them too.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_of_many_tracked_files_below_another_spelling() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let names: Vec<String> = (0..20).map(|index| format!("f{index:02}.txt")).collect();
            let committed: Vec<(String, &str)> = names
                .iter()
                .map(|name| (format!("Dir_Net/{name}"), "n"))
                .collect();
            let committed: Vec<(&str, &str)> =
                committed.iter().map(|(p, c)| (p.as_str(), *c)).collect();
            let mut on_disk: Vec<(String, &str)> = vec![("Dir_Net/kept.txt".to_string(), "k")];
            on_disk.extend(
                names
                    .iter()
                    .map(|name| (format!("Dir_net/{name}"), "changed")),
            );
            let on_disk: Vec<(&str, &str)> =
                on_disk.iter().map(|(p, c)| (p.as_str(), *c)).collect();
            let given: Vec<String> = names.iter().map(|name| format!("Dir_Net/{name}")).collect();
            let given: Vec<&str> = given.iter().map(String::as_str).collect();
            let stage = stage_layout(
                &committed,
                &on_disk,
                &given,
                stage::StageCaseChange::Keep,
                false,
                plain(),
            )
            .await;
            assert!(stage.staged, "{stage:?}");
            let expected: Vec<(&str, &'static str)> =
                given.iter().map(|path| (*path, "M")).collect();
            assert_eq!(stage.tree, layout_of(&expected));
            assert!(
                !stage.after.contains_key("Dir_net"),
                "the other spelling is merged away"
            );
        })
        .await;
    }

    /// A filesystem provider whose operations read and write in the working tree at `root`, carry
    /// out renames there, and read each directory a stage looks in for another spelling; each
    /// answer of file information, a content source, the spellings of a name, the listing of a
    /// directory or the create of a directory awaits `path_hook` before it is handed back, where
    /// given.
    struct ReadingThrough {
        root: std::path::PathBuf,
        path_hook: Option<lore_revision::fs::filesystem_provider::test_util::PathHook>,
        /// Directories whose read for the spellings of a name fails.
        failing_spellings: Vec<String>,
    }

    #[async_trait::async_trait]
    impl lore_revision::fs::filesystem_provider::FilesystemProvider for ReadingThrough {
        async fn begin_operation(
            &self,
        ) -> Result<
            Arc<lore_revision::fs::filesystem_provider::InstanceOperationImpl>,
            lore_revision::fs::filesystem_provider::FsError,
        > {
            use lore_revision::fs::filesystem_provider::StaticDispatchInstanceOperation;
            use lore_revision::fs::filesystem_provider::test_util::TestOperation;
            Ok(Arc::new(
                lore_revision::fs::filesystem_provider::InstanceOperationImpl::new(
                    StaticDispatchInstanceOperation::Test(TestOperation {
                        reads: Some(
                            lore_revision::fs::os::OsFilesystem::new(&self.root).begin_operation(),
                        ),
                        reads_spellings: true,
                        path_hook: self.path_hook.clone(),
                        failing_spellings: Arc::new(parking_lot::Mutex::new(
                            self.failing_spellings.clone(),
                        )),
                        refuses_rename: Some(|_| None),
                        ..TestOperation::default()
                    }),
                    false,
                ),
            ))
        }
    }

    /// Stages `targets` of `fixture` under `case_change` through a context over
    /// [`ReadingThrough`], and answers whether the stage succeeded and the tree it staged.
    async fn stage_reading_through(
        fixture: &TestRepository,
        targets: &[&str],
        case_change: stage::StageCaseChange,
        path_hook: Option<lore_revision::fs::filesystem_provider::test_util::PathHook>,
    ) -> (bool, Vec<(String, &'static str)>) {
        stage_reading_through_with(
            fixture,
            targets,
            StageOptions {
                case_change,
                ..Default::default()
            },
            path_hook,
        )
        .await
    }

    /// [`stage_reading_through`] under `options`.
    async fn stage_reading_through_with(
        fixture: &TestRepository,
        targets: &[&str],
        options: StageOptions,
        path_hook: Option<lore_revision::fs::filesystem_provider::test_util::PathHook>,
    ) -> (bool, Vec<(String, &'static str)>) {
        let context = reading_through(fixture, path_hook, Vec::new());
        let staged = file::stage::stage(
            context.clone(),
            &fixture.write_token,
            LoreArray::from_vec(
                targets
                    .iter()
                    .map(|target| LoreString::from(&fixture.path.join(target)))
                    .collect(),
            ),
            options,
        )
        .await;
        let tree = match &staged {
            Ok(signature) => staged_layout(&context, *signature).await,
            Err(_) => Vec::new(),
        };
        (staged.is_ok(), tree)
    }

    /// A context for `fixture` over [`ReadingThrough`], with `path_hook` and the directories whose
    /// read for the spellings of a name fails.
    fn reading_through(
        fixture: &TestRepository,
        path_hook: Option<lore_revision::fs::filesystem_provider::test_util::PathHook>,
        failing_spellings: Vec<String>,
    ) -> Arc<RepositoryContext> {
        Arc::new(
            RepositoryContext::new(
                default_repository_creation_args(
                    fixture.repository.immutable_store(),
                    fixture.repository.mutable_store.clone(),
                )
                .with_path(&fixture.path)
                .with_id(fixture.repository.id)
                .with_instance_id(fixture.repository.instance_id)
                .with_filter(
                    lore_revision::repository::load_filter(&fixture.path)
                        .expect("Failed to load the filter"),
                )
                .with_filesystem_provider(Arc::new(ReadingThrough {
                    root: fixture.path.clone(),
                    path_hook,
                    failing_spellings,
                })),
            )
            .with_write_token(fixture.write_token.share()),
        )
    }

    /// The calls a stage makes through [`ReadingThrough`], each with the path it answers for.
    type RecordedCalls = Arc<
        parking_lot::Mutex<
            Vec<(
                lore_revision::fs::filesystem_provider::test_util::PathCall,
                String,
            )>,
        >,
    >;

    /// The calls a stage makes through [`ReadingThrough`], each with the path it answers for, and a
    /// hook that records them.
    fn recorded_calls() -> (
        RecordedCalls,
        lore_revision::fs::filesystem_provider::test_util::PathHook,
    ) {
        let calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let hook: lore_revision::fs::filesystem_provider::test_util::PathHook =
            Arc::new(move |call, path| {
                recorded.lock().push((call, path.as_str().to_string()));
                Box::pin(async {})
            });
        (calls, hook)
    }

    /// How many of `calls` are `call` for one of `paths`.
    fn calls_of(
        calls: &[(
            lore_revision::fs::filesystem_provider::test_util::PathCall,
            String,
        )],
        call: &[lore_revision::fs::filesystem_provider::test_util::PathCall],
        paths: &[&str],
    ) -> usize {
        calls
            .iter()
            .filter(|(made, path)| call.contains(made) && paths.contains(&path.as_str()))
            .count()
    }

    /// A stage of tracked files deleted below one directory, held under no other spelling, lists
    /// each directory on the way, the instance root and `Top`, once where one walk runs, and at most
    /// once per walk where twenty run at once. A walk that reaches a directory after its listing is
    /// recorded lists nothing: with nineteen walks to files in sibling directories below `Top` held
    /// until a twentieth, deeper one has listed `Top` and moved on, `Top` is listed once. Each file
    /// is staged as deleted. The lookups of the paths themselves read spellings as the file system
    /// answers them, and are not counted; the walks are held at the description of their own path,
    /// which the lookup asks for where names do not fold.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_deleted_files_reads_each_directory_for_another_spelling_once() {
        use lore_revision::fs::filesystem_provider::test_util::PathCall;
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let names: Vec<String> = (0..20)
                .map(|index| format!("Top/Sub/f{index:02}.txt"))
                .collect();
            let mut committed: Vec<(&str, &str)> =
                names.iter().map(|name| (name.as_str(), "n")).collect();
            committed.push(("Top/Sub/kept.txt", "k"));
            let siblings: Vec<String> = (1..20)
                .map(|index| format!("Top/S{index:02}/x.txt"))
                .collect();
            let kept: Vec<String> = (1..20)
                .map(|index| format!("Top/S{index:02}/kept.txt"))
                .collect();
            committed.extend(siblings.iter().map(|name| (name.as_str(), "n")));
            committed.extend(kept.iter().map(|name| (name.as_str(), "k")));
            committed.push(("Top/Deep/Deeper/f00.txt", "n"));
            committed.push(("Top/Deep/Deeper/kept.txt", "k"));
            let mut on_disk: Vec<(&str, &str)> =
                kept.iter().map(|name| (name.as_str(), "k")).collect();
            on_disk.push(("Top/Sub/kept.txt", "k"));
            on_disk.push(("Top/Deep/Deeper/kept.txt", "k"));
            let on_disk = on_disk.as_slice();
            for count in [1, 20] {
                let fixture = layout_repository(&committed, on_disk).await;
                let given: Vec<&str> = names[..count].iter().map(String::as_str).collect();
                let (calls, hook) = recorded_calls();
                let (staged, tree) = stage_reading_through(
                    &fixture,
                    &given,
                    stage::StageCaseChange::Keep,
                    Some(hook),
                )
                .await;
                assert!(staged, "{count} files");
                assert_eq!(
                    tree.iter().filter(|(_, action)| *action == "D").count(),
                    count,
                    "{tree:?}"
                );
                let listed = calls_of(&calls.lock(), &[PathCall::Listing], &["", "Top"]);
                assert!(
                    (2..=2 * count).contains(&listed),
                    "{listed} listings for {count} files"
                );
                if count == 1 {
                    assert_eq!(listed, 2);
                }
            }
            let fixture = layout_repository(&committed, on_disk).await;
            let (calls, recorded) = recorded_calls();
            let (release, released) = tokio::sync::watch::channel(false);
            let hook: lore_revision::fs::filesystem_provider::test_util::PathHook =
                Arc::new(move |call, path| {
                    let recording = recorded(call, path);
                    let held = call == PathCall::FileInfo && path.as_str().starts_with("Top/S");
                    if call == PathCall::Listing && path.as_str() == "Top/Deep" {
                        release.send_replace(true);
                    }
                    let mut released = released.clone();
                    Box::pin(async move {
                        recording.await;
                        if held {
                            tokio::time::timeout(
                                std::time::Duration::from_secs(10),
                                released.wait_for(|released| *released),
                            )
                            .await
                            .expect("the deeper walk lists its directories")
                            .expect("the release is kept");
                        }
                    })
                });
            let mut given: Vec<&str> = siblings.iter().map(String::as_str).collect();
            given.push("Top/Deep/Deeper/f00.txt");
            let (staged, tree) =
                stage_reading_through(&fixture, &given, stage::StageCaseChange::Keep, Some(hook))
                    .await;
            assert!(staged);
            assert_eq!(
                tree.iter().filter(|(_, action)| *action == "D").count(),
                20,
                "{tree:?}"
            );
            assert_eq!(
                calls_of(&calls.lock(), &[PathCall::Listing], &["Top"]),
                1,
                "listings of Top once the deeper walk has recorded it"
            );
        })
        .await;
    }

    /// A stage of tracked files deleted one in each of many sibling directories below one
    /// directory lists that directory once for one file, and at most once per walk for twenty run
    /// at once, however many of its children it looks in for another spelling. The lookups of the
    /// paths themselves read spellings as the file system answers them, and are not counted.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_deleted_files_in_sibling_directories_reads_their_parent_once() {
        in_execution(async {
            let names: Vec<String> = (0..20)
                .map(|index| format!("a/d{index:02}/x.txt"))
                .collect();
            let kept: Vec<String> = (0..20)
                .map(|index| format!("a/d{index:02}/kept.txt"))
                .collect();
            let mut committed: Vec<(&str, &str)> =
                names.iter().map(|name| (name.as_str(), "x")).collect();
            committed.extend(kept.iter().map(|name| (name.as_str(), "k")));
            let on_disk: Vec<(&str, &str)> = kept.iter().map(|name| (name.as_str(), "k")).collect();
            let mut reads = Vec::new();
            for count in [1, 20] {
                let fixture = layout_repository(&committed, &on_disk).await;
                let given: Vec<&str> = names[..count].iter().map(String::as_str).collect();
                let (calls, hook) = recorded_calls();
                let (staged, tree) = stage_reading_through(
                    &fixture,
                    &given,
                    stage::StageCaseChange::Keep,
                    Some(hook),
                )
                .await;
                assert!(staged, "{count} files");
                assert_eq!(
                    tree.iter().filter(|(_, action)| *action == "D").count(),
                    count,
                    "{tree:?}"
                );
                reads.push(calls_of(
                    &calls.lock(),
                    &[lore_revision::fs::filesystem_provider::test_util::PathCall::Listing],
                    &["a"],
                ));
            }
            assert_eq!(reads[0], 1, "listings for 1 deleted file");
            assert!(
                (1..=20).contains(&reads[1]),
                "{} listings for 20 deleted files",
                reads[1]
            );
        })
        .await;
    }

    /// A tracked file whose directory the working tree holds below the only other spelling of
    /// the directory above it, beside another spelling of its own directory holding the file:
    /// under `Keep` both are renamed and merged to the tree's spellings and the file is staged as
    /// modified there; under `Rename` the tree takes the single other spelling of the directory
    /// above and the other spelling of its own directory, the tree's merged into it, and the file
    /// is staged there; under `Error` the stage fails and changes nothing. A dry run stages the
    /// same and moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_tracked_file_below_a_directory_held_under_one_other_spelling() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Top/Dir_Net/A.txt", "a")];
            let on_disk: Layout<'_> = &[
                ("top/Dir_Net/B.txt", "b"),
                ("top/Dir_net/A.txt", "a changed"),
            ];
            for (case_change, outcome) in [
                (stage::StageCaseChange::Error, None),
                (
                    stage::StageCaseChange::Keep,
                    Some((
                        "Top/Dir_Net/A.txt",
                        &[
                            ("Top/Dir_Net/A.txt", "a changed"),
                            ("Top/Dir_Net/B.txt", "b"),
                        ][..],
                    )),
                ),
                (
                    stage::StageCaseChange::Rename,
                    Some((
                        "top/Dir_net/A.txt",
                        &[
                            ("top/Dir_net/A.txt", "a changed"),
                            ("top/Dir_net/B.txt", "b"),
                        ][..],
                    )),
                ),
            ] {
                let stage = dry_run_matches_stage(
                    committed,
                    on_disk,
                    &["Top/Dir_Net/A.txt"],
                    case_change,
                    false,
                )
                .await;
                match outcome {
                    None => {
                        assert!(!stage.staged, "{case_change:?}: {stage:?}");
                        assert_eq!(stage.before, stage.after, "{case_change:?}");
                    }
                    Some((at, disk)) => {
                        assert!(stage.staged, "{case_change:?}: {stage:?}");
                        assert!(
                            stage
                                .tree
                                .iter()
                                .any(|(path, action)| path == at && *action == "M"),
                            "{case_change:?}: {stage:?}"
                        );
                        assert!(
                            !stage.tree.iter().any(|(_, action)| *action == "D"),
                            "{case_change:?}: {stage:?}"
                        );
                        assert_eq!(
                            files_on_disk(&stage),
                            expected_on_disk(disk),
                            "{case_change:?}"
                        );
                    }
                }
            }
        })
        .await;
    }

    /// Under `Rename`, three tracked files given as targets by the tree's spelling of their
    /// directory, which the working tree holds without them beside another spelling holding them:
    /// the tree takes the other spelling, the tree's merged into it, and every file is staged as
    /// modified there, as a dry run stages too.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_rename_case_of_tracked_files_below_another_spelling_as_a_dry_run() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let stage = dry_run_matches_stage(
                &[
                    ("Dir_Net/a.txt", "a"),
                    ("Dir_Net/b.txt", "b"),
                    ("Dir_Net/c.txt", "c"),
                ],
                &[
                    ("Dir_Net/kept.txt", "k"),
                    ("Dir_net/a.txt", "a changed"),
                    ("Dir_net/b.txt", "b changed"),
                    ("Dir_net/c.txt", "c changed"),
                ],
                &["Dir_Net/a.txt", "Dir_Net/b.txt", "Dir_Net/c.txt"],
                stage::StageCaseChange::Rename,
                false,
            )
            .await;
            assert!(stage.staged, "{stage:?}");
            assert_eq!(
                stage.tree,
                layout_of(&[
                    ("Dir_net/a.txt", "M"),
                    ("Dir_net/b.txt", "M"),
                    ("Dir_net/c.txt", "M"),
                ])
            );
        })
        .await;
    }

    /// A deleted tracked file whose directory the working tree holds under one other spelling than
    /// the tree's, given by the tree's spelling: the case option settles the directory before it is
    /// known that the file is gone. Under `Error` the stage fails and changes nothing; under `Keep`
    /// the directory is renamed back to the tree's spelling and the file's deletion staged; under
    /// `Rename` the tree takes the directory's spelling and the deletion is staged below it. A dry
    /// run stages the same and moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_deleted_file_below_one_other_spelling_of_its_directory() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Top/A.txt", "a"), ("Top/B.txt", "b")];
            let on_disk: Layout<'_> = &[("top/B.txt", "b")];
            for (case_change, outcome) in [
                (stage::StageCaseChange::Error, None),
                (
                    stage::StageCaseChange::Keep,
                    Some((
                        layout_of(&[("Top/A.txt", "D"), ("Top/B.txt", "-")]),
                        &[("Top/B.txt", "b")][..],
                    )),
                ),
                (
                    stage::StageCaseChange::Rename,
                    Some((
                        layout_of(&[("top/A.txt", "D"), ("top/B.txt", "-")]),
                        &[("top/B.txt", "b")][..],
                    )),
                ),
            ] {
                let stage =
                    dry_run_matches_stage(committed, on_disk, &["Top/A.txt"], case_change, false)
                        .await;
                match outcome {
                    None => {
                        assert!(!stage.staged, "{case_change:?}: {stage:?}");
                        assert_eq!(stage.before, stage.after, "{case_change:?}");
                    }
                    Some((tree, disk)) => {
                        assert!(stage.staged, "{case_change:?}: {stage:?}");
                        assert_eq!(stage.tree, tree, "{case_change:?}");
                        assert_eq!(
                            files_on_disk(&stage),
                            expected_on_disk(disk),
                            "{case_change:?}"
                        );
                    }
                }
            }
        })
        .await;
    }

    /// A deleted tracked file given in another case than the tree spells its directory, which the
    /// working tree holds under the tree's spelling alone: there is no case difference on disk, so
    /// under every case option its deletion is staged and the directory stays as it is on disk.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_deleted_file_given_in_another_case_stages_its_deletion() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Top/A.txt", "a"), ("Top/B.txt", "b")];
            let on_disk: Layout<'_> = &[("Top/B.txt", "b")];
            for case_change in CASE_OPTIONS {
                let stage =
                    dry_run_matches_stage(committed, on_disk, &["top/A.txt"], case_change, false)
                        .await;
                assert!(stage.staged, "{case_change:?}: {stage:?}");
                assert_eq!(
                    stage.tree,
                    layout_of(&[("Top/A.txt", "D"), ("Top/B.txt", "-")]),
                    "{case_change:?}"
                );
                assert_eq!(stage.before, stage.after, "{case_change:?}");
            }
        })
        .await;
    }

    /// A stage of the dirty marks, where files marked added below one directory were deleted since,
    /// lists the directory above it once for one mark, and at most once per walk for twenty run at
    /// once, and every mark is dropped. The lookups of the paths themselves read spellings as the
    /// file system answers them, and are not counted.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_deleted_added_files_reads_their_parents_once() {
        use lore_revision::fs::filesystem_provider::test_util::PathCall;
        in_execution(async {
            let committed: Layout<'_> = &[("A.txt", "a")];
            let on_disk: Layout<'_> = &[("A.txt", "a"), ("Sub/kept.txt", "k")];
            for count in [1, 20] {
                let fixture = layout_repository(committed, on_disk).await;
                let added: Vec<std::path::PathBuf> = (0..count)
                    .map(|index| fixture.path.join(format!("Sub/n{index:02}.txt")))
                    .collect();
                for path in &added {
                    test_file_write(path, b"new");
                }
                file::dirty::dirty(
                    fixture.repository.clone(),
                    LoreArray::from_vec(added.iter().map(LoreString::from).collect()),
                )
                .await
                .expect("mark the files dirty");
                for path in &added {
                    #[allow(clippy::disallowed_methods)]
                    std::fs::remove_file(path).expect("remove a marked file");
                }
                let (calls, hook) = recorded_calls();
                let (staged, tree) = stage_reading_through(
                    &fixture,
                    &[""],
                    stage::StageCaseChange::Keep,
                    Some(hook),
                )
                .await;
                assert!(staged);
                assert!(
                    !tree.iter().any(|(path, _)| path.starts_with("Sub/n")),
                    "{tree:?}"
                );
                let listed = calls_of(&calls.lock(), &[PathCall::Listing], &[""]);
                if count == 1 {
                    assert_eq!(listed, 1);
                } else {
                    assert!((1..=count).contains(&listed), "{listed} listings");
                }
            }
        })
        .await;
    }

    /// Two walks looking for another spelling of the directories on the way to their deleted files
    /// list two different parents at once: each is held in its listing until the other's listing
    /// has been answered, and both files are staged as deleted.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn walks_list_different_parents_for_another_spelling_at_once() {
        use lore_revision::fs::filesystem_provider::test_util::PathCall;
        in_execution(async {
            let committed: Layout<'_> = &[("A/S/x.txt", "x"), ("B/T/y.txt", "y")];
            let on_disk: Layout<'_> = &[("A/S/", ""), ("B/T/", "")];
            let fixture = layout_repository(committed, on_disk).await;
            let barrier = Arc::new(tokio::sync::Barrier::new(2));
            let met = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let held = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let hook: lore_revision::fs::filesystem_provider::test_util::PathHook = {
                let (barrier, met, held) = (barrier.clone(), met.clone(), held.clone());
                Arc::new(move |call, path| {
                    let first = call == PathCall::Listing
                        && ["A", "B"].contains(&path.as_str())
                        && !held.lock().contains(&path.as_str().to_string());
                    if first {
                        held.lock().push(path.as_str().to_string());
                    }
                    let (barrier, met) = (barrier.clone(), met.clone());
                    Box::pin(async move {
                        if first
                            && tokio::time::timeout(
                                std::time::Duration::from_secs(5),
                                barrier.wait(),
                            )
                            .await
                            .is_ok()
                        {
                            met.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                        }
                    })
                })
            };
            let (staged, tree) = stage_reading_through(
                &fixture,
                &["A/S/x.txt", "B/T/y.txt"],
                stage::StageCaseChange::Keep,
                Some(hook),
            )
            .await;
            assert!(staged);
            assert_eq!(tree, layout_of(&[("A/S/x.txt", "D"), ("B/T/y.txt", "D")]));
            assert_eq!(met.load(std::sync::atomic::Ordering::Acquire), 2);
        })
        .await;
    }

    /// Under `Keep`, two tracked files given as targets by the tree's spelling of their directory,
    /// held only below another spelling of it: where the walk of one has found its file missing
    /// before the walk of the other merged the other spelling, and goes on only once that merge is
    /// recorded, both files are staged as modified below the tree's spelling and neither as
    /// deleted. The walk of `b.txt` is held once its lookup has found the file missing, at the
    /// second look at its path, after the resolver's, until the walk of `a.txt` has looked its file
    /// up after the merge twice: once to find it on disk, before it records the merge, and once to
    /// stage it again, after.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_of_a_file_missed_before_another_walk_merged_its_directory() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let fixture = layout_repository(
                &[("Dir_Net/a.txt", "a"), ("Dir_Net/b.txt", "b")],
                &[
                    ("Dir_Net/kept.txt", "k"),
                    ("Dir_net/a.txt", "a changed"),
                    ("Dir_net/b.txt", "b changed"),
                ],
            )
            .await;
            let merged = Arc::new(tokio::sync::Notify::new());
            let a_present = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let b_lookups = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let root = fixture.path.clone();
            let hook: lore_revision::fs::filesystem_provider::test_util::PathHook =
                Arc::new(move |call, path| {
                    use lore_revision::fs::filesystem_provider::test_util::PathCall;
                    let (merged, a_present, b_lookups) =
                        (merged.clone(), a_present.clone(), b_lookups.clone());
                    let path = path.as_str().to_string();
                    let a_on_disk = root.join("Dir_Net/a.txt").exists();
                    Box::pin(async move {
                        use std::sync::atomic::Ordering;
                        if call != PathCall::FileInfo {
                            return;
                        }
                        if path == "Dir_Net/a.txt"
                            && a_on_disk
                            && a_present.fetch_add(1, Ordering::AcqRel) == 1
                        {
                            merged.notify_one();
                        }
                        if path == "Dir_Net/b.txt" && b_lookups.fetch_add(1, Ordering::AcqRel) == 1
                        {
                            merged.notified().await;
                        }
                    })
                });
            let (staged, tree) = tokio::time::timeout(
                std::time::Duration::from_secs(60),
                stage_reading_through(
                    &fixture,
                    &["Dir_Net/a.txt", "Dir_Net/b.txt"],
                    stage::StageCaseChange::Keep,
                    Some(hook),
                ),
            )
            .await
            .expect("the stage ends");
            assert!(staged, "{tree:?}");
            assert_eq!(
                tree,
                layout_of(&[("Dir_Net/a.txt", "M"), ("Dir_Net/b.txt", "M")])
            );
        })
        .await;
    }

    /// A dry run of a stage of the root reading the dirty marks, where a file marked dirty stands
    /// below another spelling of a tracked directory, stages what the stage does under `Keep` and
    /// `Rename`, fails where it fails under `Error`, and changes nothing on disk
    /// ([`stage_of_a_file_marked_dirty_below_another_spelling_of_its_directory`]).
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn dry_run_of_a_file_marked_dirty_below_another_spelling_of_its_directory() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "a")];
            let on_disk: Layout<'_> = &[("Dir_Net/A.txt", "a"), ("Dir_net/C.txt", "c")];
            let mut wrong = Vec::new();
            for case_change in CASE_OPTIONS {
                let marked = &["Dir_net/C.txt"];
                let dry =
                    stage_marked_layout(committed, on_disk, marked, &[], case_change, dry_run())
                        .await;
                let real =
                    stage_marked_layout(committed, on_disk, marked, &[], case_change, plain())
                        .await;
                if dry.before != dry.after
                    || (dry.staged, &dry.tree) != (real.staged, &real.tree)
                    || (!matches!(case_change, stage::StageCaseChange::Error) && !real.staged)
                {
                    wrong.push(format!("{case_change:?}: dry {dry:?}, real {real:?}"));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// The case option applies to a directory the working tree holds under the tree's spelling
    /// and another before it is known whether the rest of the path is held below it: a target the
    /// working tree does not hold, and a file marked added and deleted since, merge the other
    /// spelling into the tree's under `Keep`, as a walk of the directory does, and fail under
    /// `Error`, changing nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_missing_path_below_two_spellings_applies_the_case_option() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "a")];
            let on_disk: Layout<'_> = &[("Dir_Net/A.txt", "a"), ("Dir_net/C.txt", "c")];
            let merged = expected_on_disk(&[("Dir_Net/A.txt", "a"), ("Dir_Net/C.txt", "c")]);
            let mut wrong = Vec::new();
            for case_change in [stage::StageCaseChange::Keep, stage::StageCaseChange::Error] {
                let given = stage_layout(
                    committed,
                    on_disk,
                    &["Dir_Net/missing.txt"],
                    case_change,
                    false,
                    plain(),
                )
                .await;
                let marked = stage_marked_layout(
                    committed,
                    on_disk,
                    &["Dir_Net/N.txt"],
                    &["Dir_Net/N.txt"],
                    case_change,
                    plain(),
                )
                .await;
                let right = match case_change {
                    stage::StageCaseChange::Keep => {
                        !given.staged
                            && files_on_disk(&given) == merged
                            && marked.staged
                            && files_on_disk(&marked) == merged
                    }
                    _ => {
                        !given.staged
                            && given.before == given.after
                            && !marked.staged
                            && marked.before == marked.after
                    }
                };
                if !right {
                    wrong.push(format!(
                        "{case_change:?}: given {given:?}, marked {marked:?}"
                    ));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// Under `Rename`, a stage that merges the tree's spelling of a tracked directory on the way to
    /// a path into another spelling stages the directory's move: for a target held below the other
    /// spelling, by target and by dirty mark, a tracked file deleted there, a target given in a
    /// third spelling, a target held nowhere where the stage is forced, alone and beside another
    /// that shares its directory, and a file marked added and deleted since, given as a target and
    /// marked dirty. The tree then spells the directory as the disk does, and a scan of the working
    /// tree against the staged tree afterwards reports no change. A dry run stages the same and
    /// moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_rename_case_stages_the_move_of_a_directory_it_merges_on_the_way() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let one: Layout<'_> = &[("Dir_Net/A.txt", "a")];
            let two: Layout<'_> = &[("Dir_Net/A.txt", "a"), ("Dir_Net/B.txt", "b")];
            let on_disk: Layout<'_> = &[("Dir_Net/", ""), ("Dir_net/A.txt", "a")];
            let moved = layout_of(&[("Dir_net/A.txt", "-")]);
            let deleted = layout_of(&[("Dir_net/A.txt", "-"), ("Dir_net/B.txt", "D")]);
            let routes = [
                (one, &["Dir_Net/A.txt"][..], &[][..], false, &moved),
                (one, &[""][..], &["Dir_Net/A.txt"][..], false, &moved),
                (two, &["Dir_Net/B.txt"][..], &[][..], false, &deleted),
                (one, &["DIR_NET/A.txt"][..], &[][..], false, &moved),
                (one, &["Dir_Net/missing.txt"][..], &[][..], true, &moved),
                (
                    one,
                    &["Dir_Net/missing.txt", "Dir_Net/other.txt"][..],
                    &[][..],
                    true,
                    &moved,
                ),
                (one, &[""][..], &["Dir_Net/N.txt"][..], false, &moved),
                (
                    one,
                    &["Dir_Net/N.txt"][..],
                    &["Dir_Net/N.txt"][..],
                    false,
                    &moved,
                ),
            ];
            let mut wrong = Vec::new();
            for (committed, given, marked, force, tree) in routes {
                let globals = |dry_run| LoreGlobalArgs {
                    force: u8::from(force),
                    dry_run,
                    ..Default::default()
                };
                let dry = stage_marked_in(
                    &layout_repository(committed, on_disk).await,
                    given,
                    marked,
                    marked,
                    stage::StageCaseChange::Rename,
                    globals(1),
                )
                .await;
                let fixture = layout_repository(committed, on_disk).await;
                let real = stage_marked_in(
                    &fixture,
                    given,
                    marked,
                    marked,
                    stage::StageCaseChange::Rename,
                    globals(0),
                )
                .await;
                let (current, staged, _) =
                    state::State::deserialize_current_and_staged(fixture.repository.clone())
                        .await
                        .expect("Failed to deserialize the states");
                let staged = staged.unwrap_or(current);
                let status = test_reported(
                    &test_scan(fixture.repository.clone(), staged.clone(), staged).await,
                );
                if !real.staged
                    || real.tree != *tree
                    || files_on_disk(&real) != expected_on_disk(&[("Dir_net/A.txt", "a")])
                    || !status.is_empty()
                    || dry.before != dry.after
                    || (dry.staged, &dry.tree) != (real.staged, &real.tree)
                {
                    wrong.push(format!(
                        "{given:?} marked {marked:?}: real {real:?}, status {status:?}, dry {dry:?}"
                    ));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// New files given as targets by the tree's spelling of a tracked directory they share, held
    /// only below another spelling of it, alone and beside a tracked file held there too: under
    /// `Keep` the other spelling is merged into the tree's and the files are staged there; under
    /// `Rename` the tree takes the other spelling, the tree's merged into it, and the files are
    /// staged there; under `Error` the stage fails and changes nothing. A scan of the working tree
    /// against the staged tree afterwards reports no file added, deleted or moved, only staged
    /// files as modified, as it reports a file a plain stage staged. A dry run stages the same and
    /// moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_new_files_given_by_the_trees_spelling_of_a_shared_directory() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let new: (Layout<'_>, Layout<'_>, &[&str]) = (
                &[("Dir_Net/A.txt", "a")],
                &[
                    ("Dir_Net/A.txt", "a"),
                    ("Dir_net/C.txt", "c"),
                    ("Dir_net/D.txt", "d"),
                ],
                &["Dir_Net/C.txt", "Dir_Net/D.txt"],
            );
            let mixed: (Layout<'_>, Layout<'_>, &[&str]) = (
                &[("Dir_Net/A.txt", "a"), ("Dir_Net/B.txt", "b")],
                &[
                    ("Dir_Net/A.txt", "a"),
                    ("Dir_net/B.txt", "changed"),
                    ("Dir_net/C.txt", "c"),
                ],
                &["Dir_Net/B.txt", "Dir_Net/C.txt"],
            );
            let expected = |layout: usize, case_change| match (layout, case_change) {
                (0, stage::StageCaseChange::Keep) => (
                    layout_of(&[
                        ("Dir_Net/A.txt", "-"),
                        ("Dir_Net/C.txt", "A"),
                        ("Dir_Net/D.txt", "A"),
                    ]),
                    expected_on_disk(&[
                        ("Dir_Net/A.txt", "a"),
                        ("Dir_Net/C.txt", "c"),
                        ("Dir_Net/D.txt", "d"),
                    ]),
                ),
                (0, _) => (
                    layout_of(&[
                        ("Dir_net/A.txt", "-"),
                        ("Dir_net/C.txt", "A"),
                        ("Dir_net/D.txt", "A"),
                    ]),
                    expected_on_disk(&[
                        ("Dir_net/A.txt", "a"),
                        ("Dir_net/C.txt", "c"),
                        ("Dir_net/D.txt", "d"),
                    ]),
                ),
                (_, stage::StageCaseChange::Keep) => (
                    layout_of(&[
                        ("Dir_Net/A.txt", "-"),
                        ("Dir_Net/B.txt", "M"),
                        ("Dir_Net/C.txt", "A"),
                    ]),
                    expected_on_disk(&[
                        ("Dir_Net/A.txt", "a"),
                        ("Dir_Net/B.txt", "changed"),
                        ("Dir_Net/C.txt", "c"),
                    ]),
                ),
                (_, _) => (
                    layout_of(&[
                        ("Dir_net/A.txt", "-"),
                        ("Dir_net/B.txt", "M"),
                        ("Dir_net/C.txt", "A"),
                    ]),
                    expected_on_disk(&[
                        ("Dir_net/A.txt", "a"),
                        ("Dir_net/B.txt", "changed"),
                        ("Dir_net/C.txt", "c"),
                    ]),
                ),
            };
            let mut wrong = Vec::new();
            for (layout, (committed, on_disk, given)) in [new, mixed].into_iter().enumerate() {
                for case_change in CASE_OPTIONS {
                    let dry = stage_marked_in(
                        &layout_repository(committed, on_disk).await,
                        given,
                        &[],
                        &[],
                        case_change,
                        dry_run(),
                    )
                    .await;
                    let fixture = layout_repository(committed, on_disk).await;
                    let real =
                        stage_marked_in(&fixture, given, &[], &[], case_change, plain()).await;
                    let (current, staged, _) =
                        state::State::deserialize_current_and_staged(fixture.repository.clone())
                            .await
                            .expect("Failed to deserialize the states");
                    let staged = staged.unwrap_or(current);
                    let scan = test_reported(
                        &test_scan(fixture.repository.clone(), staged.clone(), staged).await,
                    );
                    let right = if let stage::StageCaseChange::Error = case_change {
                        !real.staged && real.error.is_some() && real.before == real.after
                    } else {
                        let (tree, disk) = expected(layout, case_change);
                        real.staged
                            && real.tree == tree
                            && files_on_disk(&real) == disk
                            && scan.iter().all(|(action, path)| {
                                action == "M" && tree.iter().any(|(staged, _)| staged == path)
                            })
                    };
                    if !right
                        || dry.before != dry.after
                        || (dry.staged, &dry.tree) != (real.staged, &real.tree)
                    {
                        wrong.push(format!(
                            "{given:?} {case_change:?}: real {real:?}, scan {scan:?}, dry {dry:?}"
                        ));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A file whose name folds as a tracked directory's is no spelling of that directory: where
    /// the working tree holds the directory under no spelling, a tracked file below it given as a
    /// target is staged as deleted under every case option and the file is left as it is; a dry
    /// run stages the same and moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_tracked_file_below_a_file_spelled_as_its_directory_stages_its_deletion() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir/A.txt", "a"), ("Other.txt", "o")];
            let on_disk: Layout<'_> = &[("dir", "f"), ("Other.txt", "o")];
            let mut wrong = Vec::new();
            for case_change in CASE_OPTIONS {
                let stage =
                    dry_run_matches_stage(committed, on_disk, &["Dir/A.txt"], case_change, false)
                        .await;
                if !stage.staged
                    || stage.tree != layout_of(&[("Dir/A.txt", "D"), ("Other.txt", "-")])
                    || files_on_disk(&stage) != expected_on_disk(on_disk)
                {
                    wrong.push(format!("{case_change:?}: {stage:?}"));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A file whose name folds as a tracked directory's is no spelling of it on the way to a forced
    /// target the working tree holds nowhere: under every case option the stage succeeds, stages
    /// nothing and leaves the working tree as it is.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn forced_stage_of_a_missing_target_beside_a_file_spelled_as_its_directory_stages_nothing()
     {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir/A.txt", "a")];
            let on_disk: Layout<'_> = &[("Dir/A.txt", "a"), ("dir", "f")];
            let mut wrong = Vec::new();
            for case_change in CASE_OPTIONS {
                let stage = stage_layout(
                    committed,
                    on_disk,
                    &["Dir/missing.txt"],
                    case_change,
                    false,
                    forced(),
                )
                .await;
                if !stage.staged
                    || stage.tree != layout_of(&[("Dir/A.txt", "-")])
                    || stage.before != stage.after
                {
                    wrong.push(format!("{case_change:?}: {stage:?}"));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A file given by the tree's spelling of its directory and held only below another spelling,
    /// where the other spelling also holds a tracked file with other content than the tree's
    /// spelling holds, fails the stage under `Keep`, forced or not, and leaves every file on disk
    /// with its own content: the merge replaces no file.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_of_a_file_held_below_another_spelling_replaces_no_file() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "a")];
            let on_disk: Layout<'_> = &[
                ("Dir_Net/A.txt", "a"),
                ("Dir_net/A.txt", "other"),
                ("Dir_net/C.txt", "c"),
            ];
            for globals in [plain(), forced()] {
                let stage = stage_layout(
                    committed,
                    on_disk,
                    &["Dir_Net/C.txt"],
                    stage::StageCaseChange::Keep,
                    false,
                    globals.clone(),
                )
                .await;
                assert!(!stage.staged, "force {}: {stage:?}", globals.force);
                assert_eq!(
                    files_on_disk(&stage),
                    expected_on_disk(on_disk),
                    "force {}",
                    globals.force
                );
            }
        })
        .await;
    }

    /// Under `Rename`, a target given by the tree's spelling of a tracked directory that the
    /// working tree holds under three spellings, the tree's among them, where only a spelling that
    /// does not win holds the file: the last in byte order of the spellings other than the tree's
    /// wins, every other spelling is merged into it before the rest of the path is looked up, the
    /// file is staged below it, and one spelling is left on disk; a dry run stages the same and
    /// moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_rename_case_of_three_spellings_merges_them_into_the_winner() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Data/t.txt", "t")];
            let on_disk: Layout<'_> = &[
                ("Data/t.txt", "t"),
                ("DATA/n.txt", "n"),
                ("data/o.txt", "o"),
            ];
            let stage = dry_run_matches_stage(
                committed,
                on_disk,
                &["Data/n.txt"],
                stage::StageCaseChange::Rename,
                false,
            )
            .await;
            assert!(stage.staged, "{stage:?}");
            assert!(
                stage
                    .tree
                    .iter()
                    .any(|(path, action)| path == "data/n.txt" && *action == "A"),
                "{stage:?}"
            );
            assert_eq!(
                files_on_disk(&stage),
                expected_on_disk(&[
                    ("data/n.txt", "n"),
                    ("data/o.txt", "o"),
                    ("data/t.txt", "t")
                ])
            );
        })
        .await;
    }

    /// Stages `targets` of `fixture` with `globals` while its directory `Sub` cannot be listed,
    /// making it listable again before anything else reads the working tree, and answers whether
    /// the stage succeeded, or `None` where the user lists `Sub` all the same, as root does, whom
    /// the permission bits do not bind.
    #[cfg(unix)]
    async fn stage_unlistable(
        fixture: &TestRepository,
        targets: Vec<LoreString>,
        globals: LoreGlobalArgs,
    ) -> Option<bool> {
        use std::os::unix::fs::PermissionsExt;

        let sub = fixture.path.join("Sub");
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o300))
            .expect("make the directory unlistable");
        let staged = if std::fs::read_dir(&sub).is_ok() {
            None
        } else {
            Some(
                LORE_CONTEXT
                    .scope(
                        test_execution_with(globals),
                        file::stage::stage(
                            fixture.repository.clone(),
                            &fixture.write_token,
                            LoreArray::from_vec(targets),
                            StageOptions::default(),
                        ),
                    )
                    .await
                    .is_ok(),
            )
        };
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755))
            .expect("make the directory listable again");
        staged
    }

    /// A read of a directory that fails while a forced stage of a target below it looks there for
    /// another spelling of the target fails the stage, rather than reading as no other spelling
    /// ([`stage_unlistable`]); the test passes over the check where the user lists the directory
    /// all the same.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_fails_where_it_cannot_list_a_directory_for_another_spelling() {
        in_execution(async {
            let fixture =
                layout_repository(&[("A.txt", "a")], &[("A.txt", "a"), ("Sub/kept.txt", "k")])
                    .await;
            let target = vec![LoreString::from(&fixture.path.join("Sub/new.txt"))];
            let Some(given) = stage_unlistable(&fixture, target, forced()).await else {
                eprintln!("skipping: the permission bits do not keep this user from listing");
                return;
            };
            assert!(!given, "the stage of a target must fail");
        })
        .await;
    }

    /// A read of a directory that fails while a stage looks for another spelling of a directory
    /// above a tracked file that is gone fails the stage, rather than staging the file's deletion
    /// ([`stage_unlistable`]); the test passes over the check where the user lists the directory
    /// all the same.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_deleted_file_below_a_directory_it_cannot_list_fails() {
        in_execution(async {
            let fixture = layout_repository(
                &[("Sub/Deep/A.txt", "a"), ("Sub/Deep/B.txt", "b")],
                &[("Sub/Deep/B.txt", "b")],
            )
            .await;
            let target = vec![LoreString::from(&fixture.path.join("Sub/Deep/A.txt"))];
            let Some(staged) = stage_unlistable(&fixture, target, plain()).await else {
                eprintln!("skipping: the permission bits do not keep this user from listing");
                return;
            };
            assert!(!staged, "the stage of the deleted file must fail");
        })
        .await;
    }

    /// A stage of the dirty marks, where a file marked added below a directory that cannot be
    /// listed was deleted since, keeps the mark: the working tree cannot tell that the path is
    /// gone, which counts as the path being there, so the stage succeeds and stages the deletion
    /// of the added file rather than dropping it ([`stage_unlistable`]). The test passes over the
    /// check where the user lists the directory all the same.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_mark_below_a_directory_it_cannot_list_stages_its_deletion() {
        in_execution(async {
            let fixture =
                layout_repository(&[("A.txt", "a")], &[("A.txt", "a"), ("Sub/kept.txt", "k")])
                    .await;
            let new = fixture.path.join("Sub/new.txt");
            test_file_write(&new, b"new");
            file::dirty::dirty(
                fixture.repository.clone(),
                LoreArray::from_vec(vec![LoreString::from(&new)]),
            )
            .await
            .expect("mark the file dirty");
            #[allow(clippy::disallowed_methods)]
            std::fs::remove_file(&new).expect("remove the marked file");
            let root = vec![LoreString::from(&fixture.path)];
            let Some(marked) = stage_unlistable(&fixture, root, plain()).await else {
                eprintln!("skipping: the permission bits do not keep this user from listing");
                return;
            };
            assert!(marked, "the stage of the dirty mark succeeds");
            assert_eq!(
                next_layout(&fixture.repository).await,
                layout_of(&[("A.txt", "-"), ("Sub/new.txt", "D")])
            );
        })
        .await;
    }

    /// A new file given by the tree's spelling of its directory, which the working tree holds
    /// beside another spelling the file stands below: under `Keep` the other spelling is merged
    /// into the tree's and the file is staged as added; under `Error` the stage fails. Neither
    /// takes the file for a path that is not there.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_file_given_by_the_trees_spelling_and_held_below_another() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "a")];
            let on_disk: Layout<'_> = &[("Dir_Net/A.txt", "a"), ("Dir_net/C.txt", "c")];
            let mut wrong = Vec::new();
            for globals in [plain(), forced()] {
                let keep = stage_layout(
                    committed,
                    on_disk,
                    &["Dir_Net/C.txt"],
                    stage::StageCaseChange::Keep,
                    true,
                    globals.clone(),
                )
                .await;
                if !keep.staged
                    || keep.tree != layout_of(&[("Dir_Net/A.txt", "-"), ("Dir_Net/C.txt", "A")])
                {
                    wrong.push(format!("Keep, force {}: {keep:?}", globals.force));
                }
                let error = stage_layout(
                    committed,
                    on_disk,
                    &["Dir_Net/C.txt"],
                    stage::StageCaseChange::Error,
                    true,
                    globals.clone(),
                )
                .await;
                if error.staged {
                    wrong.push(format!("Error, force {}: {:?}", globals.force, error.tree));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A status scan of a tracked directory the working tree holds beside another spelling, the
    /// tracked file changed and a new file below the other spelling, reports each change once:
    /// the tracked file as modified under the tree's spelling, and the new file as added at its
    /// path on disk; no deletion of a file that is there or never was, no move of the directory,
    /// and no add of the other spelling, which is no directory of its own.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn status_scan_of_two_spellings_of_a_directory_reports_each_change_once() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let fixture = layout_repository(
                &[("Dir_Net/A.txt", "a")],
                &[("Dir_Net/A.txt", "a changed"), ("Dir_net/C.txt", "c")],
            )
            .await;
            let (current, staged, _) =
                state::State::deserialize_current_and_staged(fixture.repository.clone())
                    .await
                    .expect("Failed to deserialize the states");
            let staged = staged.unwrap_or_else(|| current.clone());
            let mut reported =
                test_reported(&test_scan(fixture.repository.clone(), staged, current).await);
            reported.sort();
            assert_eq!(
                reported,
                [
                    ("A".to_string(), "Dir_net/C.txt".to_string()),
                    ("M".to_string(), "Dir_Net/A.txt".to_string())
                ]
            );
        })
        .await;
    }

    /// A tracked file replaced by a directory the working tree holds under the file's spelling and
    /// another, staged by a walk and given as a target, the directory under either spelling or a
    /// file below it: under `Keep` the other spelling is merged into the tree's, and the file is
    /// staged as replaced by the directory there; under `Rename` the tree's is merged into the
    /// other, and the file is staged as replaced by the directory under that spelling; under
    /// `Error` the stage fails. Where the two hold one file with other content, the stage fails
    /// under every case option and changes nothing. A dry run stages the same and moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_tracked_file_replaced_by_two_spellings_of_a_directory() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Data", "d"), ("Other.txt", "o")];
            let alike: Layout<'_> = &[("Data/x.txt", "x"), ("data/x.txt", "x"), ("Other.txt", "o")];
            let apart: Layout<'_> = &[("Data/x.txt", "x"), ("data/x.txt", "y"), ("Other.txt", "o")];
            let mut wrong = Vec::new();
            for (on_disk, case_change) in [alike, apart]
                .into_iter()
                .flat_map(|on_disk| CASE_OPTIONS.map(|case_change| (on_disk, case_change)))
            {
                for (given, scan) in [
                    (&[""][..], true),
                    (&["Data"][..], false),
                    (&["Data/x.txt"][..], false),
                    (&["data"][..], false),
                ] {
                    let stage =
                        dry_run_matches_stage(committed, on_disk, given, case_change, scan).await;
                    let right = match (on_disk == alike, case_change) {
                        (true, stage::StageCaseChange::Keep) => {
                            stage.staged
                                && stage.tree
                                    == layout_of(&[
                                        ("Data", "D"),
                                        ("Data/x.txt", "A"),
                                        ("Other.txt", "-"),
                                    ])
                                && files_on_disk(&stage)
                                    == expected_on_disk(&[("Data/x.txt", "x"), ("Other.txt", "o")])
                        }
                        (true, stage::StageCaseChange::Rename) => {
                            stage.staged
                                && stage.tree
                                    == layout_of(&[
                                        ("Data", "D"),
                                        ("Other.txt", "-"),
                                        ("data/x.txt", "A"),
                                    ])
                                && files_on_disk(&stage)
                                    == expected_on_disk(&[("Other.txt", "o"), ("data/x.txt", "x")])
                        }
                        _ => !stage.staged && stage.before == stage.after,
                    };
                    if !right {
                        wrong.push(format!(
                            "{:?} {case_change:?} {given:?}: {stage:?}",
                            on_disk[1].1
                        ));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A walk of a directory where several tracked files are replaced by directories of the same
    /// names reads the directory, for listings and spellings alike, as often as a walk of it where
    /// nothing changes kind, and stages each kind change.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn walk_of_kind_changes_reads_the_directory_no_more_than_one_without() {
        use lore_revision::fs::filesystem_provider::test_util::PathCall;
        in_execution(async {
            let committed: Layout<'_> = &[
                ("Top/a", "a"),
                ("Top/b", "b"),
                ("Top/c", "c"),
                ("Top/k.txt", "k"),
            ];
            let retyped: Layout<'_> = &[
                ("Top/a/x", "x"),
                ("Top/b/x", "x"),
                ("Top/c/x", "x"),
                ("Top/k.txt", "k"),
            ];
            let mut reads = Vec::new();
            for on_disk in [committed, retyped] {
                let fixture = layout_repository(committed, on_disk).await;
                let (calls, hook) = recorded_calls();
                let (staged, tree) = stage_reading_through_with(
                    &fixture,
                    &["Top"],
                    StageOptions {
                        case_change: stage::StageCaseChange::Keep,
                        scan: true,
                        ..Default::default()
                    },
                    Some(hook),
                )
                .await;
                assert!(staged, "{on_disk:?}");
                if on_disk == retyped {
                    assert_eq!(
                        tree.iter()
                            .filter(|(path, action)| path.ends_with("/x") && *action == "A")
                            .count(),
                        3,
                        "{tree:?}"
                    );
                }
                reads.push(calls_of(
                    &calls.lock(),
                    &[PathCall::Listing, PathCall::Spellings],
                    &["Top"],
                ));
            }
            assert_eq!(
                reads[0], reads[1],
                "reads of Top without and with kind changes"
            );
        })
        .await;
    }

    /// A kind change given as a target, where the directory holding it cannot be read for the
    /// spellings of its name, fails the stage rather than reading as no other spelling, under every
    /// case option; staged by a walk, which settled the spellings already, it reads nothing and is
    /// staged.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn kind_change_below_a_directory_it_cannot_read_for_spellings_fails() {
        in_execution(async {
            let committed: Layout<'_> = &[("Top/a", "a"), ("Top/k.txt", "k")];
            let on_disk: Layout<'_> = &[("Top/a/x", "x"), ("Top/k.txt", "k")];
            for case_change in CASE_OPTIONS {
                for (target, scan) in [("Top/a", false), ("Top", true)] {
                    let fixture = layout_repository(committed, on_disk).await;
                    let context = reading_through(&fixture, None, vec!["Top".to_string()]);
                    let staged = file::stage::stage(
                        context,
                        &fixture.write_token,
                        LoreArray::from_vec(vec![LoreString::from(&fixture.path.join(target))]),
                        StageOptions {
                            case_change,
                            scan,
                            ..Default::default()
                        },
                    )
                    .await;
                    if scan {
                        assert!(staged.is_ok(), "{case_change:?} walk: {staged:?}");
                    } else {
                        assert!(
                            staged.as_ref().is_err_and(stage::StageError::is_internal),
                            "{case_change:?} target: {staged:?}"
                        );
                    }
                }
            }
        })
        .await;
    }

    /// Under `Rename`, a walk listing two spellings of a file with the same content takes the
    /// spelling that differs from the tree's, also where the tree's sorts last in byte order, and
    /// the last in byte order where the tree tracks neither; the other is dropped from disk. A dry
    /// run stages the same and moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_rename_case_walk_of_two_file_spellings_takes_the_one_the_tree_lacks() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let on_disk: Layout<'_> = &[
                ("Orange.txt", "held"),
                ("orange.txt", "held"),
                ("Other.txt", "o"),
            ];
            let mut wrong = Vec::new();
            for (committed, tree, disk) in [
                (
                    &[("orange.txt", "held"), ("Other.txt", "o")][..],
                    layout_of(&[("Orange.txt", "R"), ("Other.txt", "-")]),
                    expected_on_disk(&[("Orange.txt", "held"), ("Other.txt", "o")]),
                ),
                (
                    &[("Other.txt", "o")][..],
                    layout_of(&[("Other.txt", "-"), ("orange.txt", "A")]),
                    expected_on_disk(&[("Other.txt", "o"), ("orange.txt", "held")]),
                ),
            ] {
                let stage = dry_run_matches_stage(
                    committed,
                    on_disk,
                    &[""],
                    stage::StageCaseChange::Rename,
                    true,
                )
                .await;
                if !stage.staged || stage.tree != tree || files_on_disk(&stage) != disk {
                    wrong.push(format!("{committed:?}: {stage:?}"));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// Under `Rename`, targets that spell directories in two cases, where the working tree holds
    /// each spelling apart, resolve one component at a time as a stage of the root with a scan
    /// does: a directory the tree holds neither spelling of takes the last in byte order, one
    /// the tree holds takes the spelling that differs from the tree's, the last in byte order of
    /// those where several do, every other spelling merged into it, at every level, and every
    /// file given is staged below the spellings taken. A dry run stages the same and moves
    /// nothing, and a forced stage stages the same paths, a tracked file given as modified.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_rename_case_of_targets_spelling_directories_apart_matches_a_scan() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            /// What a stage starts from, the targets it is given, and the tree it stages and the
            /// files it leaves on disk.
            type TargetsLayout<'a> = (
                Layout<'a>,
                Layout<'a>,
                &'a [&'a str],
                Vec<(String, &'static str)>,
                Layout<'a>,
            );
            let layouts: [TargetsLayout<'_>; 3] = [
                (
                    &[("Other.txt", "o")],
                    &[("Other.txt", "o"), ("Dir/a.txt", "a"), ("dir/b.txt", "b")],
                    &["Dir/a.txt", "dir/b.txt"],
                    layout_of(&[("Other.txt", "-"), ("dir/a.txt", "A"), ("dir/b.txt", "A")]),
                    &[("Other.txt", "o"), ("dir/a.txt", "a"), ("dir/b.txt", "b")],
                ),
                (
                    &[("A/b/x", "x")],
                    &[("A/b/x", "x"), ("a/B/y", "y")],
                    &["A/b/x", "a/B/y"],
                    layout_of(&[("a/B/x", "-"), ("a/B/y", "A")]),
                    &[("a/B/x", "x"), ("a/B/y", "y")],
                ),
                (
                    &[("Dir/a.txt", "a")],
                    &[("Dir/a.txt", "a"), ("DIR/b.txt", "b"), ("dir/c.txt", "c")],
                    &["Dir/a.txt", "DIR/b.txt", "dir/c.txt"],
                    layout_of(&[("dir/a.txt", "-"), ("dir/b.txt", "A"), ("dir/c.txt", "A")]),
                    &[("dir/a.txt", "a"), ("dir/b.txt", "b"), ("dir/c.txt", "c")],
                ),
            ];
            let mut wrong = Vec::new();
            for (committed, on_disk, given, tree, disk) in layouts {
                let scan = stage_layout(
                    committed,
                    on_disk,
                    &[""],
                    stage::StageCaseChange::Rename,
                    true,
                    plain(),
                )
                .await;
                let dry = stage_layout(
                    committed,
                    on_disk,
                    given,
                    stage::StageCaseChange::Rename,
                    false,
                    dry_run(),
                )
                .await;
                for globals in [plain(), forced()] {
                    let stage = stage_layout(
                        committed,
                        on_disk,
                        given,
                        stage::StageCaseChange::Rename,
                        false,
                        globals.clone(),
                    )
                    .await;
                    let paths = |tree: &[(String, &str)]| -> Vec<String> {
                        tree.iter().map(|(path, _)| path.clone()).collect()
                    };
                    let staged_as_expected = if globals.force == 0 {
                        stage.tree == tree
                            && (scan.staged, &scan.tree) == (stage.staged, &stage.tree)
                            && (dry.staged, &dry.tree) == (stage.staged, &stage.tree)
                    } else {
                        paths(&stage.tree) == paths(&tree)
                    };
                    if !stage.staged
                        || !staged_as_expected
                        || files_on_disk(&stage) != expected_on_disk(disk)
                        || dry.before != dry.after
                    {
                        wrong.push(format!(
                            "{given:?}, force {}: {stage:?}, scan {:?}, dry {dry:?}",
                            globals.force, scan.tree
                        ));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A forced stage with a scan of targets that spell one tracked directory in two cases, beside
    /// another tracked directory the working tree holds only under another spelling, or under
    /// both, with a target below it the working tree does not hold: each directory takes the
    /// spelling the case option takes ([`stage::StageCaseChange::Keep`] the tree's,
    /// [`stage::StageCaseChange::Rename`] the one that differs from it), any other spelling merged
    /// into it, the files given are staged below it and the absent target is staged deleted.
    /// The layouts place the directory the stage unifies directly below the directory read for
    /// another spelling, below it when that directory lies deeper, two levels below it, and above
    /// another directory it unifies, and leave the absent target alone below it or replace it by a
    /// file the working tree holds. Each stage succeeds, holds one node per name folded to lower
    /// case, and loses no file.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_an_absent_target_below_a_directory_the_stage_respelled_stages_its_deletion() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            /// A case option, the layout committed, the layout on disk, the targets, the tree the
            /// stage stages and the files it leaves on disk.
            type RespelledLayout<'a> = (
                stage::StageCaseChange,
                Layout<'a>,
                Layout<'a>,
                &'a [&'a str],
                Vec<(String, &'static str)>,
                Layout<'a>,
            );
            use stage::StageCaseChange::Keep;
            use stage::StageCaseChange::Rename;
            let committed: Layout<'_> = &[
                ("c/snobro/a.txt", "a"),
                ("c/snobro/b.txt", "b"),
                ("c/tubeman/a.txt", "t"),
                ("c/tubeman/gone.txt", "g"),
            ];
            let nested: Layout<'_> = &[
                ("c/x/snobro/a.txt", "a"),
                ("c/x/snobro/b.txt", "b"),
                ("c/x/tubeman/a.txt", "t"),
                ("c/x/tubeman/gone.txt", "g"),
            ];
            let below: Layout<'_> = &[
                ("c/snobro/a.txt", "a"),
                ("c/snobro/b.txt", "b"),
                ("c/x/tubeman/a.txt", "t"),
                ("c/x/tubeman/gone.txt", "g"),
            ];
            let inner: Layout<'_> = &[
                ("c/snobro/a.txt", "a"),
                ("c/snobro/b.txt", "b"),
                ("c/tubeman/sub/a.txt", "t"),
                ("c/tubeman/sub/gone.txt", "g"),
            ];
            let with_other: Layout<'_> = &[
                ("c/snobro/a.txt", "a"),
                ("c/snobro/b.txt", "b"),
                ("c/tubeman/a.txt", "t"),
                ("c/tubeman/gone.txt", "g"),
                ("c/tubeman/other.txt", "o"),
            ];
            let layouts: [RespelledLayout<'_>; 8] = [
                (
                    Keep,
                    committed,
                    &[
                        ("c/snobro/a.txt", "a"),
                        ("c/Snobro/b.txt", "b"),
                        ("c/Tubeman/a.txt", "t"),
                    ],
                    &[
                        "c/snobro/a.txt",
                        "c/Snobro/b.txt",
                        "c/Tubeman/a.txt",
                        "c/Tubeman/gone.txt",
                    ],
                    layout_of(&[
                        ("c/snobro/a.txt", "M"),
                        ("c/snobro/b.txt", "M"),
                        ("c/tubeman/a.txt", "M"),
                        ("c/tubeman/gone.txt", "D"),
                    ]),
                    &[
                        ("c/snobro/a.txt", "a"),
                        ("c/snobro/b.txt", "b"),
                        ("c/tubeman/a.txt", "t"),
                    ],
                ),
                (
                    Keep,
                    with_other,
                    &[
                        ("c/snobro/a.txt", "a"),
                        ("c/Snobro/b.txt", "b"),
                        ("c/Tubeman/a.txt", "t"),
                        ("c/Tubeman/other.txt", "o"),
                    ],
                    &[
                        "c/snobro/a.txt",
                        "c/Snobro/b.txt",
                        "c/Tubeman/a.txt",
                        "c/Tubeman/other.txt",
                    ],
                    layout_of(&[
                        ("c/snobro/a.txt", "M"),
                        ("c/snobro/b.txt", "M"),
                        ("c/tubeman/a.txt", "M"),
                        ("c/tubeman/gone.txt", "-"),
                        ("c/tubeman/other.txt", "M"),
                    ]),
                    &[
                        ("c/snobro/a.txt", "a"),
                        ("c/snobro/b.txt", "b"),
                        ("c/tubeman/a.txt", "t"),
                        ("c/tubeman/other.txt", "o"),
                    ],
                ),
                (
                    Keep,
                    committed,
                    &[
                        ("c/snobro/a.txt", "a"),
                        ("c/Snobro/b.txt", "b"),
                        ("c/Tubeman/a.txt", "t"),
                    ],
                    &["c/snobro/a.txt", "c/Snobro/b.txt", "c/Tubeman/gone.txt"],
                    layout_of(&[
                        ("c/snobro/a.txt", "M"),
                        ("c/snobro/b.txt", "M"),
                        ("c/tubeman/a.txt", "-"),
                        ("c/tubeman/gone.txt", "D"),
                    ]),
                    &[
                        ("c/snobro/a.txt", "a"),
                        ("c/snobro/b.txt", "b"),
                        ("c/tubeman/a.txt", "t"),
                    ],
                ),
                (
                    Keep,
                    nested,
                    &[
                        ("c/x/snobro/a.txt", "a"),
                        ("c/x/Snobro/b.txt", "b"),
                        ("c/x/Tubeman/a.txt", "t"),
                    ],
                    &[
                        "c/x/snobro/a.txt",
                        "c/x/Snobro/b.txt",
                        "c/x/Tubeman/a.txt",
                        "c/x/Tubeman/gone.txt",
                    ],
                    layout_of(&[
                        ("c/x/snobro/a.txt", "M"),
                        ("c/x/snobro/b.txt", "M"),
                        ("c/x/tubeman/a.txt", "M"),
                        ("c/x/tubeman/gone.txt", "D"),
                    ]),
                    &[
                        ("c/x/snobro/a.txt", "a"),
                        ("c/x/snobro/b.txt", "b"),
                        ("c/x/tubeman/a.txt", "t"),
                    ],
                ),
                (
                    Keep,
                    below,
                    &[
                        ("c/snobro/a.txt", "a"),
                        ("c/Snobro/b.txt", "b"),
                        ("c/x/Tubeman/a.txt", "t"),
                    ],
                    &[
                        "c/snobro/a.txt",
                        "c/Snobro/b.txt",
                        "c/x/Tubeman/a.txt",
                        "c/x/Tubeman/gone.txt",
                    ],
                    layout_of(&[
                        ("c/snobro/a.txt", "M"),
                        ("c/snobro/b.txt", "M"),
                        ("c/x/tubeman/a.txt", "M"),
                        ("c/x/tubeman/gone.txt", "D"),
                    ]),
                    &[
                        ("c/snobro/a.txt", "a"),
                        ("c/snobro/b.txt", "b"),
                        ("c/x/tubeman/a.txt", "t"),
                    ],
                ),
                (
                    Keep,
                    inner,
                    &[
                        ("c/snobro/a.txt", "a"),
                        ("c/Snobro/b.txt", "b"),
                        ("c/Tubeman/Sub/a.txt", "t"),
                    ],
                    &[
                        "c/snobro/a.txt",
                        "c/Snobro/b.txt",
                        "c/Tubeman/Sub/a.txt",
                        "c/Tubeman/Sub/gone.txt",
                    ],
                    layout_of(&[
                        ("c/snobro/a.txt", "M"),
                        ("c/snobro/b.txt", "M"),
                        ("c/tubeman/sub/a.txt", "M"),
                        ("c/tubeman/sub/gone.txt", "D"),
                    ]),
                    &[
                        ("c/snobro/a.txt", "a"),
                        ("c/snobro/b.txt", "b"),
                        ("c/tubeman/sub/a.txt", "t"),
                    ],
                ),
                (
                    Keep,
                    committed,
                    &[
                        ("c/snobro/a.txt", "a"),
                        ("c/Snobro/b.txt", "b"),
                        ("c/Tubeman/a.txt", "t"),
                        ("c/tubeman/x.txt", "x"),
                    ],
                    &[
                        "c/snobro/a.txt",
                        "c/Snobro/b.txt",
                        "c/Tubeman/a.txt",
                        "c/Tubeman/gone.txt",
                    ],
                    layout_of(&[
                        ("c/snobro/a.txt", "M"),
                        ("c/snobro/b.txt", "M"),
                        ("c/tubeman/a.txt", "M"),
                        ("c/tubeman/gone.txt", "D"),
                    ]),
                    &[
                        ("c/snobro/a.txt", "a"),
                        ("c/snobro/b.txt", "b"),
                        ("c/tubeman/a.txt", "t"),
                        ("c/tubeman/x.txt", "x"),
                    ],
                ),
                (
                    Rename,
                    committed,
                    &[
                        ("c/snobro/a.txt", "a"),
                        ("c/Snobro/b.txt", "b"),
                        ("c/Tubeman/a.txt", "t"),
                        ("c/tubeman/x.txt", "x"),
                    ],
                    &[
                        "c/snobro/a.txt",
                        "c/Snobro/b.txt",
                        "c/Tubeman/a.txt",
                        "c/Tubeman/gone.txt",
                    ],
                    layout_of(&[
                        ("c/Snobro/a.txt", "M"),
                        ("c/Snobro/b.txt", "M"),
                        ("c/Tubeman/a.txt", "M"),
                        ("c/Tubeman/gone.txt", "D"),
                    ]),
                    &[
                        ("c/Snobro/a.txt", "a"),
                        ("c/Snobro/b.txt", "b"),
                        ("c/Tubeman/a.txt", "t"),
                        ("c/Tubeman/x.txt", "x"),
                    ],
                ),
            ];
            let mut wrong = Vec::new();
            for (row, (case_change, committed, on_disk, given, tree, disk)) in
                layouts.into_iter().enumerate()
            {
                let stage =
                    stage_layout(committed, on_disk, given, case_change, true, forced()).await;
                if !stage.staged
                    || stage.tree != tree
                    || !one_spelling_per_folded_path(&stage.tree)
                    || files_on_disk(&stage) != expected_on_disk(disk)
                {
                    wrong.push(format!("{row}, {case_change:?} {given:?}: {stage:?}"));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// Under `Rename`, twenty targets below a directory the tree holds neither of the two
    /// spellings of, given in both, list the instance root once, and are staged below the last
    /// in byte order.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_rename_case_of_targets_spelling_a_directory_apart_lists_its_parent_once() {
        use lore_revision::fs::filesystem_provider::test_util::PathCall;
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let names: Vec<String> = (0..20)
                .map(|index| {
                    format!(
                        "{}/f{index:02}.txt",
                        if index % 2 == 0 { "Dir" } else { "dir" }
                    )
                })
                .collect();
            let mut on_disk: Vec<(&str, &str)> =
                names.iter().map(|name| (name.as_str(), "f")).collect();
            on_disk.push(("Other.txt", "o"));
            let fixture = layout_repository(&[("Other.txt", "o")], &on_disk).await;
            let given: Vec<&str> = names.iter().map(String::as_str).collect();
            let (calls, hook) = recorded_calls();
            let (staged, tree) =
                stage_reading_through(&fixture, &given, stage::StageCaseChange::Rename, Some(hook))
                    .await;
            assert!(staged);
            assert_eq!(
                tree.iter()
                    .filter(|(path, action)| path.starts_with("dir/") && *action == "A")
                    .count(),
                20,
                "{tree:?}"
            );
            assert_eq!(calls_of(&calls.lock(), &[PathCall::Listing], &[""]), 1);
        })
        .await;
    }

    /// A new file given below a directory the tree holds nothing at, where the working tree holds
    /// that directory under the given spelling and another, the file below the other: `Keep` and
    /// `Rename` take the last spelling in byte order, merge the other into it on disk and stage
    /// the file there; `Error` fails and changes nothing. A dry run stages the same and moves
    /// nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_new_file_below_two_spellings_of_a_new_directory_takes_the_last() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Other.txt", "o")];
            let on_disk: Layout<'_> = &[("Other.txt", "o"), ("Dir/", ""), ("dir/new.txt", "n")];
            let mut wrong = Vec::new();
            for case_change in CASE_OPTIONS {
                let stage =
                    dry_run_matches_stage(committed, on_disk, &["Dir/new.txt"], case_change, false)
                        .await;
                let right = if let stage::StageCaseChange::Error = case_change {
                    !stage.staged && stage.before == stage.after
                } else {
                    stage.staged
                        && stage.tree == layout_of(&[("Other.txt", "-"), ("dir/new.txt", "A")])
                        && files_on_disk(&stage)
                            == expected_on_disk(&[("Other.txt", "o"), ("dir/new.txt", "n")])
                };
                if !right {
                    wrong.push(format!("{case_change:?}: {stage:?}"));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// Under `Rename`, targets spelling a directory in two cases, where the working tree holds
    /// both, beside ten targets in a directory spelled once: the stage reads that directory for no
    /// other spelling, and stages every file.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_rename_case_of_targets_spelling_a_directory_apart_reads_no_other_directory() {
        use lore_revision::fs::filesystem_provider::test_util::PathCall;
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let names: Vec<String> = (0..10)
                .map(|index| format!("Other/f{index:02}.txt"))
                .collect();
            let committed: Vec<(&str, &str)> =
                names.iter().map(|name| (name.as_str(), "f")).collect();
            let mut on_disk = committed.clone();
            on_disk.extend([("Dir/a.txt", "a"), ("dir/b.txt", "b")]);
            let fixture = layout_repository(&committed, &on_disk).await;
            let mut given: Vec<&str> = names.iter().map(String::as_str).collect();
            given.extend(["Dir/a.txt", "dir/b.txt"]);
            let (calls, hook) = recorded_calls();
            let (staged, tree) =
                stage_reading_through(&fixture, &given, stage::StageCaseChange::Rename, Some(hook))
                    .await;
            assert!(staged);
            assert_eq!(
                tree.iter()
                    .filter(|(path, _)| path.starts_with("dir/"))
                    .count(),
                2,
                "{tree:?}"
            );
            assert_eq!(
                calls_of(
                    &calls.lock(),
                    &[PathCall::Spellings, PathCall::Listing],
                    &["Other"]
                ),
                0
            );
        })
        .await;
    }

    /// A new file given below a directory the tree holds as `DIR`, where the working tree holds it
    /// as `Dir`, the spelling given, and as `dir`, the file below `dir`: `Keep` merges both into
    /// the tree's spelling and `Rename` takes `dir`, the last in byte order, each staging the file
    /// there; `Error` fails and changes nothing, forced or not. A dry run stages the same and moves
    /// nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_new_file_below_two_other_spellings_of_a_tracked_directory_settles_them() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("DIR/x.txt", "x")];
            let on_disk: Layout<'_> = &[("Dir/x.txt", "x"), ("dir/new.txt", "n")];
            let mut wrong = Vec::new();
            for (case_change, taken) in [
                (stage::StageCaseChange::Keep, "DIR"),
                (stage::StageCaseChange::Rename, "dir"),
            ] {
                let stage =
                    dry_run_matches_stage(committed, on_disk, &["Dir/new.txt"], case_change, false)
                        .await;
                let (new, held) = (format!("{taken}/new.txt"), format!("{taken}/x.txt"));
                if !stage.staged
                    || stage.tree != layout_of(&[(new.as_str(), "A"), (held.as_str(), "-")])
                    || files_on_disk(&stage)
                        != expected_on_disk(&[(new.as_str(), "n"), (held.as_str(), "x")])
                {
                    wrong.push(format!("{case_change:?}: {stage:?}"));
                }
            }
            for globals in [plain(), forced(), dry_run()] {
                let stage = stage_layout(
                    committed,
                    on_disk,
                    &["Dir/new.txt"],
                    stage::StageCaseChange::Error,
                    false,
                    globals.clone(),
                )
                .await;
                if stage.staged || stage.before != stage.after {
                    wrong.push(format!("Error, force {}: {stage:?}", globals.force));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// Targets that spell a tracked directory two ways, below each a file, one of them tracked and
    /// deleted since, where the working tree holds both spellings apart: under `Keep` the tree's
    /// spelling takes the other's files and under `Rename` the last in byte order of those that
    /// differ from the tree's takes every other's, as a stage of the root with a scan does, the
    /// deletion staged below it; under `Error` the stage fails and changes nothing. A dry run
    /// stages what the stage stages and moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn dry_run_of_targets_spelling_a_directory_apart_stages_what_the_stage_does() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let mut wrong = Vec::new();
            for (committed, on_disk, given, kept_as) in [
                (
                    &[("Dir/a.txt", "a"), ("Dir/z.txt", "z")][..],
                    &[("Dir/a.txt", "a"), ("dir/c.txt", "c")][..],
                    &["Dir/z.txt", "dir/c.txt"][..],
                    "Dir",
                ),
                (
                    &[("DIR/a.txt", "a"), ("DIR/z.txt", "z")][..],
                    &[("Dir/a.txt", "a"), ("dir/c.txt", "c")][..],
                    &["Dir/a.txt", "dir/c.txt", "DIR/z.txt"][..],
                    "DIR",
                ),
            ] {
                for case_change in CASE_OPTIONS {
                    let real =
                        stage_layout(committed, on_disk, given, case_change, false, plain()).await;
                    let dry =
                        stage_layout(committed, on_disk, given, case_change, false, dry_run())
                            .await;
                    let scan =
                        stage_layout(committed, on_disk, &[""], case_change, true, plain()).await;
                    let winner = match case_change {
                        stage::StageCaseChange::Keep => kept_as,
                        _ => "dir",
                    };
                    let tree = layout_of(&[
                        (&*format!("{winner}/a.txt"), "-"),
                        (&*format!("{winner}/c.txt"), "A"),
                        (&*format!("{winner}/z.txt"), "D"),
                    ]);
                    let right = if let stage::StageCaseChange::Error = case_change {
                        !real.staged && real.before == real.after
                    } else {
                        real.staged
                            && real.tree == tree
                            && (scan.staged, &scan.tree) == (true, &tree)
                    };
                    if !right
                        || dry.before != dry.after
                        || (dry.staged, &dry.tree) != (real.staged, &real.tree)
                    {
                        wrong.push(format!(
                            "{given:?} {case_change:?}: real {real:?}, dry {dry:?}, scan {:?}",
                            scan.tree
                        ));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// Targets that spell a directory two ways, where the working tree holds the spellings apart,
    /// stage under `Keep` and `Rename` what a stage of the root with a scan stages of the files they
    /// name, every spelling merged on disk into the one it takes, as the scan merges them, and fail
    /// under `Error`, changing nothing: a tracked
    /// directory the tree spells a third way, two new spellings below a tracked directory, and a
    /// tracked directory held under three spellings, two of them given. A dry run stages the same
    /// and moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_targets_spelling_a_directory_two_ways_matches_a_scan_under_each_option() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let layouts: [(Layout<'_>, Layout<'_>, &[&str]); 3] = [
                (
                    &[("DIR/x.txt", "x")],
                    &[("Dir/x.txt", "x"), ("dir/y.txt", "y")],
                    &["DIR/x.txt", "dir/y.txt"],
                ),
                (
                    &[("Dir/a.txt", "a")],
                    &[
                        ("Dir/a.txt", "a"),
                        ("Dir/New/x.txt", "x"),
                        ("dir/new/y.txt", "y"),
                    ],
                    &["Dir/New/x.txt", "dir/new/y.txt"],
                ),
                (
                    &[("Dir/a.txt", "a")],
                    &[("Dir/a.txt", "a"), ("DIR/b.txt", "b"), ("dir/c.txt", "c")],
                    &["Dir/a.txt", "dir/c.txt"],
                ),
            ];
            let mut wrong = Vec::new();
            for (committed, on_disk, given) in layouts {
                for case_change in CASE_OPTIONS {
                    let stage =
                        dry_run_matches_stage(committed, on_disk, given, case_change, false).await;
                    let right = if let stage::StageCaseChange::Error = case_change {
                        !stage.staged && stage.before == stage.after
                    } else {
                        let scan =
                            stage_layout(committed, on_disk, &[""], case_change, true, plain())
                                .await;
                        let named: Vec<(String, &str)> = scan
                            .tree
                            .iter()
                            .filter(|(path, action)| {
                                *action == "-"
                                    || given.iter().any(|target| target.eq_ignore_ascii_case(path))
                            })
                            .cloned()
                            .collect();
                        stage.staged
                            && scan.staged
                            && stage.tree == named
                            && files_on_disk(&stage) == files_on_disk(&scan)
                    };
                    if !right {
                        wrong.push(format!("{given:?} {case_change:?}: {stage:?}"));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// Under `Error`, targets that spell a tracked directory two ways, where the working tree
    /// holds the other spelling as a file, fail the stage, forced or not, and change nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_error_case_of_targets_spelling_a_directory_as_a_file_fails() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir/a.txt", "a")];
            let on_disk: Layout<'_> = &[("Dir/a.txt", "a"), ("dir", "f")];
            for globals in [plain(), forced()] {
                let stage = stage_layout(
                    committed,
                    on_disk,
                    &["Dir/a.txt", "dir/x.txt"],
                    stage::StageCaseChange::Error,
                    false,
                    globals.clone(),
                )
                .await;
                assert!(!stage.staged, "force {}: {stage:?}", globals.force);
                assert_eq!(stage.before, stage.after, "force {}", globals.force);
            }
        })
        .await;
    }

    /// Targets that name a directory itself, beside a path below another spelling of it, where the
    /// working tree holds the spellings apart: under `Keep` and `Rename` the directory is settled as
    /// a directory, every spelling merged into the one it takes, and the targets stage what a stage
    /// of the root with a scan stages; under `Error` the stage fails and changes nothing. A dry run
    /// stages the same and moves nothing. Two new spellings, a tracked directory the tree spells a
    /// third way, a new directory below a tracked one, the other spelling given as the directory,
    /// and both spellings given as directories.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_directory_target_beside_its_other_spelling_matches_a_scan() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let new: Layout<'_> = &[("Other.txt", "o"), ("NEW/a.txt", "a"), ("new/b.txt", "b")];
            let layouts: [(Layout<'_>, Layout<'_>, &[&str]); 5] = [
                (&[("Other.txt", "o")], new, &["NEW", "new/b.txt"]),
                (&[("Other.txt", "o")], new, &["new", "NEW/a.txt"]),
                (
                    &[("DIR/x.txt", "x")],
                    &[("Dir/x.txt", "x"), ("dir/y.txt", "y")],
                    &["Dir", "dir/y.txt"],
                ),
                (
                    &[("Dir/a.txt", "a")],
                    &[
                        ("Dir/a.txt", "a"),
                        ("Dir/New/x.txt", "x"),
                        ("Dir/new/y.txt", "y"),
                    ],
                    &["Dir/New", "Dir/new/y.txt"],
                ),
                (&[("Other.txt", "o")], new, &["NEW", "new"]),
            ];
            let mut wrong = Vec::new();
            for (committed, on_disk, given) in layouts {
                for case_change in CASE_OPTIONS {
                    let real =
                        stage_layout(committed, on_disk, given, case_change, true, plain()).await;
                    let dry =
                        stage_layout(committed, on_disk, given, case_change, true, dry_run()).await;
                    let right = if let stage::StageCaseChange::Error = case_change {
                        !real.staged && real.before == real.after
                    } else {
                        let scan =
                            stage_layout(committed, on_disk, &[""], case_change, true, plain())
                                .await;
                        real.staged
                            && (scan.staged, &scan.tree) == (true, &real.tree)
                            && files_on_disk(&scan) == files_on_disk(&real)
                    };
                    if !right
                        || dry.before != dry.after
                        || (dry.staged, &dry.tree) != (real.staged, &real.tree)
                    {
                        wrong.push(format!(
                            "{given:?} {case_change:?}: real {real:?}, dry {dry:?}"
                        ));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A directory target whose other spelling the working tree holds as a file fails the stage
    /// under every case option, forced or not, and changes nothing: a file and a directory of one
    /// folded name cannot be merged.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_directory_target_beside_a_file_spelled_as_it_fails() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Other.txt", "o")];
            let on_disk: Layout<'_> = &[("Other.txt", "o"), ("NEW/a.txt", "a"), ("new", "f")];
            let mut wrong = Vec::new();
            for case_change in CASE_OPTIONS {
                for globals in [plain(), forced(), dry_run()] {
                    let stage = stage_layout(
                        committed,
                        on_disk,
                        &["NEW", "new"],
                        case_change,
                        true,
                        globals.clone(),
                    )
                    .await;
                    if stage.staged || stage.before != stage.after {
                        wrong.push(format!("{case_change:?} {globals:?}: {stage:?}"));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A directory target given alone under one of two spellings stages that spelling alone and
    /// leaves the other on disk under every case option, as a single target is staged; and targets
    /// naming a file under two spellings stage the first given and leave the other under `Keep` and
    /// `Rename`, and fail under `Error`, the last component being a file.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_one_spelling_given_alone_or_of_a_file_spelled_twice_stages_it_as_given() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Other.txt", "o")];
            let directory: Layout<'_> =
                &[("Other.txt", "o"), ("NEW/a.txt", "a"), ("new/b.txt", "b")];
            let files: Layout<'_> = &[("Other.txt", "o"), ("A.txt", "a"), ("a.txt", "b")];
            let mut wrong = Vec::new();
            for case_change in CASE_OPTIONS {
                let alone =
                    dry_run_matches_stage(committed, directory, &["NEW"], case_change, true).await;
                if !alone.staged
                    || alone.tree != layout_of(&[("NEW/a.txt", "A"), ("Other.txt", "-")])
                    || alone.before != alone.after
                {
                    wrong.push(format!("alone {case_change:?}: {alone:?}"));
                }
                let twice =
                    dry_run_matches_stage(committed, files, &["A.txt", "a.txt"], case_change, true)
                        .await;
                let right = if let stage::StageCaseChange::Error = case_change {
                    !twice.staged && twice.before == twice.after
                } else {
                    twice.staged
                        && twice.tree == layout_of(&[("A.txt", "A"), ("Other.txt", "-")])
                        && twice.before == twice.after
                };
                if !right {
                    wrong.push(format!("twice {case_change:?}: {twice:?}"));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A new directory given as a target below the tree's spelling of its parent, where the working
    /// tree holds it only below another spelling of the parent and there under two spellings: under
    /// `Keep` and `Rename` the parent's spellings and the directory's are merged, and the target
    /// stages what a stage of the root with a scan stages; under `Error` the stage fails and changes
    /// nothing. A dry run stages the same and moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_new_directory_below_another_spelling_of_its_parent_held_twice() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "a")];
            let on_disk: Layout<'_> = &[
                ("Dir_Net/A.txt", "a"),
                ("Dir_net/Sub/x.txt", "x"),
                ("Dir_net/SUB/y.txt", "y"),
            ];
            let mut wrong = Vec::new();
            for case_change in CASE_OPTIONS {
                let stage =
                    dry_run_matches_stage(committed, on_disk, &["Dir_Net/Sub"], case_change, true)
                        .await;
                let right = if let stage::StageCaseChange::Error = case_change {
                    !stage.staged && stage.before == stage.after
                } else {
                    let scan =
                        stage_layout(committed, on_disk, &[""], case_change, true, plain()).await;
                    stage.staged
                        && (scan.staged, &scan.tree) == (true, &stage.tree)
                        && files_on_disk(&scan) == files_on_disk(&stage)
                };
                if !right {
                    wrong.push(format!("{case_change:?}: {stage:?}"));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// Nested directories each held under two spellings, two and three levels deep, staged as
    /// targets and by a stage of the root with a scan: under `Keep` and `Rename` a dry run stages
    /// exactly what the real run stages, a file the merges reach through two or three spellings in
    /// turn included, and moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn dry_run_of_nested_merges_stages_what_the_stage_does() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let two: (Layout<'_>, Layout<'_>, &[&str]) = (
                &[("A/B/x", "x")],
                &[("A/B/x", "x"), ("a/b/y", "y"), ("A/b/z", "z")],
                &["A/B/x", "a/b/y", "A/b/z"],
            );
            let three: (Layout<'_>, Layout<'_>, &[&str]) = (
                &[("A/B/C/x", "x")],
                &[
                    ("A/B/C/x", "x"),
                    ("a/b/c/y", "y"),
                    ("A/b/c/z", "z"),
                    ("A/B/c/w", "w"),
                ],
                &["A/B/C/x", "a/b/c/y", "A/b/c/z", "A/B/c/w"],
            );
            let mut wrong = Vec::new();
            for (committed, on_disk, given) in [two, three] {
                for case_change in [stage::StageCaseChange::Keep, stage::StageCaseChange::Rename] {
                    for (paths, scan) in [(given, false), (&[""][..], true)] {
                        let real =
                            stage_layout(committed, on_disk, paths, case_change, scan, plain())
                                .await;
                        let dry =
                            stage_layout(committed, on_disk, paths, case_change, scan, dry_run())
                                .await;
                        let files = on_disk.len();
                        if !real.staged
                            || real.tree.len() != files
                            || dry.before != dry.after
                            || (dry.staged, &dry.tree) != (real.staged, &real.tree)
                        {
                            wrong.push(format!(
                                "{paths:?} {case_change:?}: real {real:?}, dry {dry:?}"
                            ));
                        }
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A directory target given alone, under a spelling of its parent the working tree does not hold,
    /// where it holds the parent under two other spellings and the directory below each under
    /// another spelling: under `Keep` and `Rename` the parent's spellings and the directory's are
    /// merged, and the target stages what a stage of the root with a scan stages; under `Error`
    /// the stage fails and changes nothing. A dry run stages the same and moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_directory_target_held_ambiguously_matches_a_scan() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir/a.txt", "a")];
            let on_disk: Layout<'_> = &[
                ("Dir/a.txt", "a"),
                ("Dir/NEW/x.txt", "x"),
                ("DIR/new/y.txt", "y"),
            ];
            let mut wrong = Vec::new();
            for case_change in CASE_OPTIONS {
                let stage =
                    dry_run_matches_stage(committed, on_disk, &["dir/NEW"], case_change, true)
                        .await;
                let right = if let stage::StageCaseChange::Error = case_change {
                    !stage.staged && stage.before == stage.after
                } else {
                    let scan =
                        stage_layout(committed, on_disk, &[""], case_change, true, plain()).await;
                    stage.staged
                        && (scan.staged, &scan.tree) == (true, &stage.tree)
                        && files_on_disk(&scan) == files_on_disk(&stage)
                };
                if !right {
                    wrong.push(format!("{case_change:?}: {stage:?}"));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A symbolic link below a spelling of a directory that a merge of spellings answers for in a
    /// dry run, under each spelling: a link to a directory outside the working tree, a link to a
    /// file outside it, a dangling link, and a link two levels down, reached through two merges in
    /// turn. `Keep` merges the spelling the tree lacks into the tree's, and `Rename` the tree's
    /// into the other. Under each, a stage of the root with a scan, and one of both spellings given
    /// as targets, stage as a dry run exactly what the real run stages, the link passed over as it
    /// is in a listing, and nothing below the link's target staged.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn dry_run_of_a_merge_passes_over_a_symbolic_link_it_answers_for() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let outside = generate_tempdir();
            std::fs::create_dir_all(outside.join("dir")).expect("create the outside directory");
            test_file_write(&outside.join("dir/inside.txt"), b"inside");
            test_file_write(&outside.join("file.txt"), b"file");
            let one: Layout<'_> = &[("A/x", "x")];
            let two: Layout<'_> = &[("A/B/x", "x")];
            let deep: Layout<'_> = &[("A/B/x", "x"), ("a/b/", ""), ("A/b/z", "z")];
            let layouts: [(Layout<'_>, Layout<'_>, &str, std::path::PathBuf, &[&str]); 7] = [
                (one, &[("A/x", "x"), ("a/", "")], "a/link", outside.join("dir"), &["A", "a"]),
                (one, &[("A/x", "x"), ("a/", "")], "a/link", outside.join("file.txt"), &["A", "a"]),
                (one, &[("A/x", "x"), ("a/", "")], "a/link", outside.join("nothing"), &["A", "a"]),
                (two, deep, "a/b/link", outside.join("dir"), &["A/B", "a/b", "A/b"]),
                (one, &[("A/x", "x"), ("a/", "")], "A/link", outside.join("dir"), &["A", "a"]),
                (one, &[("A/x", "x"), ("a/", "")], "A/link", outside.join("file.txt"), &["A", "a"]),
                (two, deep, "A/B/link", outside.join("dir"), &["A/B", "a/b", "A/b"]),
            ];
            let mut wrong = Vec::new();
            for (committed, on_disk, link, target, given) in layouts {
                for case_change in [stage::StageCaseChange::Keep, stage::StageCaseChange::Rename] {
                    for (paths, scan) in [(&[""][..], true), (given, true)] {
                        let stage = |globals| {
                            let target = target.clone();
                            stage_layout_with(
                                committed,
                                on_disk,
                                paths,
                                case_change,
                                scan,
                                globals,
                                move |root| {
                                    std::os::unix::fs::symlink(&target, root.join(link))
                                        .expect("create the link");
                                },
                            )
                        };
                        let real = stage(plain()).await;
                        let dry = stage(dry_run()).await;
                        if !real.staged
                            || real.tree.iter().any(|(path, _)| path.contains("link"))
                            || dry.before != dry.after
                            || (dry.staged, &dry.tree) != (real.staged, &real.tree)
                        {
                            wrong.push(format!(
                                "{link} -> {target:?} {paths:?} {case_change:?}: real {real:?}, dry {dry:?}"
                            ));
                        }
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// The three case options.
    const CASE_OPTIONS: [stage::StageCaseChange; 3] = [
        stage::StageCaseChange::Error,
        stage::StageCaseChange::Keep,
        stage::StageCaseChange::Rename,
    ];

    /// Two spellings of a directory the ignore file excludes, with or without files of one name
    /// holding other content, are not the stage's to merge: under every case option a stage of
    /// the root, and a dry run, succeed and leave both where they are, staging nothing below them.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_two_spellings_the_ignore_file_excludes_leaves_them_alone() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[(".loreignore", "Build/\n"), ("Other.txt", "o")];
            let clashing: Layout<'_> = &[
                (".loreignore", "Build/\n"),
                ("Other.txt", "o"),
                ("Build/a.o", "one"),
                ("build/a.o", "two"),
                ("build/b.o", "b"),
            ];
            let apart: Layout<'_> = &[
                (".loreignore", "Build/\n"),
                ("Other.txt", "o"),
                ("Build/a.o", "one"),
                ("build/b.o", "b"),
            ];
            let mut wrong = Vec::new();
            for (on_disk, case_change) in [clashing, apart]
                .into_iter()
                .flat_map(|on_disk| CASE_OPTIONS.map(|case_change| (on_disk, case_change)))
            {
                for globals in [plain(), dry_run()] {
                    let stage = stage_layout(
                        committed,
                        on_disk,
                        &[""],
                        case_change,
                        true,
                        globals.clone(),
                    )
                    .await;
                    if !stage.staged
                        || stage.before != stage.after
                        || stage
                            .tree
                            .iter()
                            .any(|(path, _)| path.to_lowercase().starts_with("build"))
                    {
                        wrong.push(format!(
                            "{} files, {case_change:?}, dry run {}: staged {} {:?}, on disk {:?}",
                            on_disk.len(),
                            globals.dry_run,
                            stage.staged,
                            stage.tree,
                            stage.after.keys().collect::<Vec<_>>()
                        ));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// Under `Keep`, a file the ignore file excludes below another spelling of a tracked directory
    /// moves with the merge and stays unstaged, and the tracked files are staged below the tree's
    /// spelling; where both spellings hold an excluded file of one name with other content, the
    /// merge fails and both keep theirs.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_merge_carries_an_excluded_file_and_replaces_none() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[(".loreignore", "*.tmp\n"), ("Dir_Net/A.txt", "a")];
            let carried: Layout<'_> = &[
                (".loreignore", "*.tmp\n"),
                ("Dir_Net/A.txt", "a"),
                ("Dir_net/C.txt", "c"),
                ("Dir_net/x.tmp", "x"),
            ];
            let stage = dry_run_matches_stage(
                committed,
                carried,
                &[""],
                stage::StageCaseChange::Keep,
                true,
            )
            .await;
            assert!(stage.staged, "{stage:?}");
            assert_eq!(
                files_on_disk(&stage),
                expected_on_disk(&[
                    (".loreignore", "*.tmp\n"),
                    ("Dir_Net/A.txt", "a"),
                    ("Dir_Net/C.txt", "c"),
                    ("Dir_Net/x.tmp", "x")
                ])
            );
            assert_eq!(
                stage.tree,
                layout_of(&[
                    (".loreignore", "-"),
                    ("Dir_Net/A.txt", "-"),
                    ("Dir_Net/C.txt", "A")
                ])
            );

            let clashing: Layout<'_> = &[
                (".loreignore", "*.tmp\n"),
                ("Dir_Net/A.txt", "a"),
                ("Dir_Net/x.tmp", "one"),
                ("Dir_net/x.tmp", "two"),
            ];
            let stage = dry_run_matches_stage(
                committed,
                clashing,
                &[""],
                stage::StageCaseChange::Keep,
                true,
            )
            .await;
            assert!(!stage.staged, "{stage:?}");
            assert_eq!(stage.before, stage.after);
        })
        .await;
    }

    /// Two spellings of a directory the view excludes, which the working tree holds anyway, with
    /// or without files of one name holding other content, are not the stage's to merge: under
    /// every case option a stage of the root, and a dry run, succeed, leave both where they are
    /// and stage no change below them.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_two_spellings_the_view_excludes_leaves_them_alone() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Out/a.txt", "a"), ("In/b.txt", "b")];
            let clashing: Layout<'_> = &[
                ("In/b.txt", "b"),
                ("Out/a.txt", "a"),
                ("out/a.txt", "other"),
                ("out/c.txt", "c"),
            ];
            let apart: Layout<'_> = &[("In/b.txt", "b"), ("Out/a.txt", "a"), ("out/c.txt", "c")];
            let mut wrong = Vec::new();
            for (on_disk, case_change) in [clashing, apart]
                .into_iter()
                .flat_map(|on_disk| CASE_OPTIONS.map(|case_change| (on_disk, case_change)))
            {
                for globals in [plain(), dry_run()] {
                    let stage = stage_layout_with(
                        committed,
                        on_disk,
                        &[""],
                        case_change,
                        true,
                        globals.clone(),
                        |root| {
                            test_file_write(
                                &root
                                    .join(lore_revision::repository::DOT_LORE)
                                    .join(lore_revision::repository::VIEW_FILTER),
                                b"/Out/\n",
                            );
                        },
                    )
                    .await;
                    if !stage.staged
                        || stage.before != stage.after
                        || stage.tree != layout_of(&[("In/b.txt", "-"), ("Out/a.txt", "-")])
                    {
                        wrong.push(format!(
                            "{} files, {case_change:?}, dry run {}: staged {} {:?}, on disk {:?}",
                            on_disk.len(),
                            globals.dry_run,
                            stage.staged,
                            stage.tree,
                            stage.after.keys().collect::<Vec<_>>()
                        ));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// The global arguments of a forced dry run.
    fn forced_dry_run() -> LoreGlobalArgs {
        LoreGlobalArgs {
            force: 1,
            dry_run: 1,
            ..Default::default()
        }
    }

    /// Stages one layout forced, as a dry run and for real, and checks that the forced dry run
    /// changed nothing on disk and nothing the instance holds staged, and staged what the forced
    /// stage staged. Answers the forced stage's outcome.
    async fn forced_dry_run_matches_stage(
        committed: Layout<'_>,
        on_disk: Layout<'_>,
        case_change: stage::StageCaseChange,
        prepare: impl Fn(&std::path::Path),
    ) -> CaseStage {
        let dry = stage_layout_with(
            committed,
            on_disk,
            &[""],
            case_change,
            true,
            forced_dry_run(),
            &prepare,
        )
        .await;
        let real = stage_layout_with(
            committed,
            on_disk,
            &[""],
            case_change,
            true,
            forced(),
            &prepare,
        )
        .await;
        assert_eq!(
            dry.before, dry.after,
            "{case_change:?}: the forced dry run changed the working tree"
        );
        assert_eq!(
            dry.next,
            unchanged(committed),
            "{case_change:?}: the forced dry run stored a staged tree"
        );
        assert_eq!(
            (dry.staged, &dry.tree),
            (real.staged, &real.tree),
            "{case_change:?}: the forced dry run staged other than the forced stage"
        );
        real
    }

    /// A forced stage of the root takes two spellings of a directory the ignore file excludes, as
    /// its walk takes every entry: under `Keep` and `Rename` the first spelling in byte order is
    /// merged into the last and the files below are staged there, and where both hold a file of
    /// one name with other content the stage fails and changes nothing; under `Error` it fails
    /// and changes nothing. A forced dry run stages what the forced stage does and moves nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn forced_stage_of_two_spellings_the_ignore_file_excludes_merges_them() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[(".loreignore", "Build/\n"), ("Other.txt", "o")];
            let clashing: Layout<'_> = &[
                (".loreignore", "Build/\n"),
                ("Other.txt", "o"),
                ("Build/a.o", "one"),
                ("build/a.o", "two"),
                ("build/b.o", "b"),
            ];
            let apart: Layout<'_> = &[
                (".loreignore", "Build/\n"),
                ("Other.txt", "o"),
                ("Build/a.o", "one"),
                ("build/b.o", "b"),
            ];
            for case_change in CASE_OPTIONS {
                let stage =
                    forced_dry_run_matches_stage(committed, clashing, case_change, |_| {}).await;
                assert!(!stage.staged, "{case_change:?}: {stage:?}");
                assert_eq!(stage.before, stage.after, "{case_change:?}");
                assert_eq!(stage.next, unchanged(committed), "{case_change:?}");

                let stage =
                    forced_dry_run_matches_stage(committed, apart, case_change, |_| {}).await;
                if matches!(case_change, stage::StageCaseChange::Error) {
                    assert!(!stage.staged, "{stage:?}");
                    assert_eq!(stage.before, stage.after);
                    continue;
                }
                assert!(stage.staged, "{case_change:?}: {stage:?}");
                assert_eq!(
                    stage.tree,
                    layout_of(&[
                        (".loreignore", "M"),
                        ("Other.txt", "M"),
                        ("build/a.o", "A"),
                        ("build/b.o", "A")
                    ]),
                    "{case_change:?}"
                );
                assert_eq!(
                    files_on_disk(&stage),
                    expected_on_disk(&[
                        (".loreignore", "Build/\n"),
                        ("Other.txt", "o"),
                        ("build/a.o", "one"),
                        ("build/b.o", "b")
                    ]),
                    "{case_change:?}"
                );
            }
        })
        .await;
    }

    /// A forced stage of the root takes two spellings of a tracked directory the view excludes, as
    /// its walk takes every entry: `Keep` merges the other spelling into the tree's and `Rename`
    /// the tree's into the other, staging the files below the one taken, and where both hold a
    /// file of one name with other content the stage fails and changes nothing; under `Error` it
    /// fails and changes nothing. A forced dry run stages what the forced stage does and moves
    /// nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn forced_stage_of_two_spellings_the_view_excludes_merges_them() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Out/a.txt", "a"), ("In/b.txt", "b")];
            let clashing: Layout<'_> = &[
                ("In/b.txt", "b"),
                ("Out/a.txt", "a"),
                ("out/a.txt", "other"),
                ("out/c.txt", "c"),
            ];
            let apart: Layout<'_> = &[("In/b.txt", "b"), ("Out/a.txt", "a"), ("out/c.txt", "c")];
            let view = |root: &std::path::Path| {
                test_file_write(
                    &root
                        .join(lore_revision::repository::DOT_LORE)
                        .join(lore_revision::repository::VIEW_FILTER),
                    b"/Out/\n",
                );
            };
            for case_change in CASE_OPTIONS {
                let stage =
                    forced_dry_run_matches_stage(committed, clashing, case_change, view).await;
                assert!(!stage.staged, "{case_change:?}: {stage:?}");
                assert_eq!(stage.before, stage.after, "{case_change:?}");
                assert_eq!(stage.next, unchanged(committed), "{case_change:?}");

                let stage = forced_dry_run_matches_stage(committed, apart, case_change, view).await;
                let (tree, disk) = match case_change {
                    stage::StageCaseChange::Error => {
                        assert!(!stage.staged, "{stage:?}");
                        assert_eq!(stage.before, stage.after);
                        continue;
                    }
                    stage::StageCaseChange::Keep => (
                        layout_of(&[("In/b.txt", "M"), ("Out/a.txt", "M"), ("Out/c.txt", "A")]),
                        &[("In/b.txt", "b"), ("Out/a.txt", "a"), ("Out/c.txt", "c")][..],
                    ),
                    stage::StageCaseChange::Rename => (
                        layout_of(&[("In/b.txt", "M"), ("out/a.txt", "M"), ("out/c.txt", "A")]),
                        &[("In/b.txt", "b"), ("out/a.txt", "a"), ("out/c.txt", "c")][..],
                    ),
                };
                assert!(stage.staged, "{case_change:?}: {stage:?}");
                assert_eq!(stage.tree, tree, "{case_change:?}");
                assert_eq!(
                    files_on_disk(&stage),
                    expected_on_disk(disk),
                    "{case_change:?}"
                );
            }
        })
        .await;
    }

    /// A tracked file beside an untracked directory spelled apart from it, which the ignore file
    /// excludes as a directory: under every case option a stage of the root, or of the file, and
    /// a dry run of either, stage the file's change and leave the directory as it is. Forced, a
    /// stage of the root takes the directory, and a file against a directory of one folded name
    /// fails the stage and changes nothing, as does a forced dry run; the file given alone is
    /// staged, as it is without the ignore file.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_tracked_file_beside_an_ignored_directory_spelled_apart_stages_the_file() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let lower: (Layout<'_>, Layout<'_>, &str) = (
                &[(".loreignore", "build/\n"), ("build", "held")],
                &[
                    (".loreignore", "build/\n"),
                    ("build", "changed"),
                    ("Build/x.o", "x"),
                ],
                "build",
            );
            let upper: (Layout<'_>, Layout<'_>, &str) = (
                &[(".loreignore", "build/\n"), ("Build", "held")],
                &[
                    (".loreignore", "build/\n"),
                    ("Build", "changed"),
                    ("build/x.o", "x"),
                ],
                "Build",
            );
            let mut wrong = Vec::new();
            for ((committed, on_disk, file), case_change) in [lower, upper]
                .into_iter()
                .flat_map(|layout| CASE_OPTIONS.map(|case_change| (layout, case_change)))
            {
                for given in [&[""][..], &[file]] {
                    for globals in [plain(), dry_run(), forced(), forced_dry_run()] {
                        let stage = stage_layout(
                            committed,
                            on_disk,
                            given,
                            case_change,
                            true,
                            globals.clone(),
                        )
                        .await;
                        let right = if globals.force > 0 && given[0].is_empty() {
                            !stage.staged && stage.next == unchanged(committed)
                        } else {
                            stage.staged
                                && stage.tree == layout_of(&[(".loreignore", "-"), (file, "M")])
                        };
                        if !right || stage.before != stage.after {
                            wrong.push(format!(
                                "{file}, {case_change:?}, given {given:?}, force {}, dry run {}: \
                                 staged {} {:?}, error {:?}, disk changed {}",
                                globals.force,
                                globals.dry_run,
                                stage.staged,
                                stage.tree,
                                stage.error,
                                stage.before != stage.after
                            ));
                        }
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A tracked file the working tree holds as a symbolic link to a file, beside an untracked
    /// directory spelled apart from it that the ignore file excludes: under every case option a
    /// stage of the root, and a dry run, stage the file's deletion, as they do without the
    /// directory, and change nothing on disk. The link is not the file: it is never followed.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_tracked_file_held_as_a_link_beside_an_ignored_directory_stages_its_deletion()
     {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[
                (".loreignore", "build/\n"),
                ("build", "held"),
                ("t.txt", "t"),
            ];
            let beside: Layout<'_> = &[
                (".loreignore", "build/\n"),
                ("t.txt", "t"),
                ("Build/x.o", "x"),
            ];
            let alone: Layout<'_> = &[(".loreignore", "build/\n"), ("t.txt", "t")];
            let mut wrong = Vec::new();
            for on_disk in [beside, alone] {
                for case_change in CASE_OPTIONS {
                    for globals in [plain(), dry_run()] {
                        let stage = stage_layout_with(
                            committed,
                            on_disk,
                            &[""],
                            case_change,
                            true,
                            globals.clone(),
                            |root| {
                                std::os::unix::fs::symlink(root.join("t.txt"), root.join("build"))
                                    .expect("Failed to create the link");
                            },
                        )
                        .await;
                        let deleted =
                            layout_of(&[(".loreignore", "-"), ("build", "D"), ("t.txt", "-")]);
                        if !stage.staged || stage.tree != deleted || stage.before != stage.after {
                            wrong.push(format!(
                                "{} entries, {case_change:?}, dry run {}: staged {} {:?}, \
                                 error {:?}, disk changed {}",
                                on_disk.len(),
                                globals.dry_run,
                                stage.staged,
                                stage.tree,
                                stage.error,
                                stage.before != stage.after
                            ));
                        }
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A symbolic link to a directory outside the repository, standing under another spelling of a
    /// tracked directory the working tree holds, is not that directory: under every case option,
    /// a stage of the root or of a file through the link, forced or as a dry run, leaves the
    /// tracked files below the tree's spelling in the tree, and leaves the working tree, the link
    /// and the directory it names as they are. Under `Rename`, the stage of the file fails.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_a_link_under_another_spelling_of_a_directory_leaves_it_alone() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let outside = generate_tempdir();
            test_file_write(&outside.join("C.txt"), b"outside");
            let outside_path = outside.to_path_buf();
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "a")];
            let mut wrong = Vec::new();
            for given in [&[""][..], &["Dir_net/C.txt"]] {
                for case_change in CASE_OPTIONS {
                    for globals in [plain(), forced(), dry_run()] {
                        let stage = stage_layout_with(
                            committed,
                            committed,
                            given,
                            case_change,
                            true,
                            globals.clone(),
                            |root| {
                                std::os::unix::fs::symlink(&outside_path, root.join("Dir_net"))
                                    .expect("create the link");
                            },
                        )
                        .await;
                        let moved = stage.tree.iter().any(|(path, _)| path == "Dir_net/A.txt");
                        let renamed_through = matches!(case_change, stage::StageCaseChange::Rename)
                            && !given[0].is_empty()
                            && (stage.staged || stage.next != unchanged(committed));
                        if stage.before != stage.after
                            || moved
                            || renamed_through
                            || std::fs::read(outside_path.join("C.txt")).ok().as_deref()
                                != Some(&b"outside"[..])
                        {
                            wrong.push(format!(
                                "{given:?}, {case_change:?}, force {}, dry run {}: staged {} {:?}",
                                globals.force, globals.dry_run, stage.staged, stage.tree
                            ));
                        }
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// The repository root given together with other targets, among them a file below another
    /// spelling of a tracked directory and a third spelling of that directory, stages what the
    /// root alone stages: under `Keep` the other spelling is merged into the tree's and every file
    /// is staged below it, and under `Error` the stage fails and changes nothing.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_the_root_together_with_other_targets_stages_what_the_root_does() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "a")];
            let on_disk: Layout<'_> = &[("Dir_Net/A.txt", "a changed"), ("Dir_net/C.txt", "c")];
            for given in [
                &["", "Dir_net/C.txt"][..],
                &["Dir_net/C.txt", ""],
                &["", "DIR_NET", "Dir_Net/A.txt"],
            ] {
                let keep = dry_run_matches_stage(
                    committed,
                    on_disk,
                    given,
                    stage::StageCaseChange::Keep,
                    true,
                )
                .await;
                assert!(keep.staged, "{given:?}: {keep:?}");
                assert_eq!(
                    files_on_disk(&keep),
                    expected_on_disk(&[("Dir_Net/A.txt", "a changed"), ("Dir_Net/C.txt", "c")]),
                    "{given:?}"
                );
                assert_eq!(
                    keep.tree,
                    layout_of(&[("Dir_Net/A.txt", "M"), ("Dir_Net/C.txt", "A")]),
                    "{given:?}"
                );
                let error = stage_layout(
                    committed,
                    on_disk,
                    given,
                    stage::StageCaseChange::Error,
                    true,
                    plain(),
                )
                .await;
                assert!(!error.staged, "{given:?}: {error:?}");
                assert_eq!(error.before, error.after, "{given:?}");
                assert_eq!(error.next, unchanged(committed), "{given:?}");
            }
        })
        .await;
    }

    /// What stands in a working tree under a name that is not text.
    #[cfg(unix)]
    #[derive(Clone, Copy, Debug)]
    enum Untextual {
        /// A file.
        File,
        /// A directory holding a file named in text.
        Directory,
    }

    /// Places below `root`, in the directory `under`, an entry of `kind` named
    /// [`untextual_name`].
    #[cfg(unix)]
    fn place_untextual(root: &std::path::Path, under: &str, kind: Untextual) {
        let path = root.join(under).join(untextual_name());
        match kind {
            Untextual::File => test_file_write(&path, b"bytes"),
            Untextual::Directory => {
                std::fs::create_dir_all(&path).expect("Create directory failed");
                test_file_write(&path.join("x.txt"), b"x");
            }
        }
    }

    /// Where `stage` is not the rejection of a name that is not text, what it did instead: the
    /// stage fails for an invalid path naming the entry ([`names_the_untextual_entry`]), stages
    /// nothing over `committed` and changes nothing on disk.
    #[cfg(unix)]
    fn not_rejected(stage: &CaseStage, committed: Layout<'_>) -> Option<String> {
        let rejected = !stage.staged
            && matches!(
                &stage.error,
                Some(stage::StageError::InvalidPath(invalid)) if names_the_untextual_entry(&invalid.path)
            )
            && stage.before == stage.after
            && stage.next == unchanged(committed);
        (!rejected).then(|| {
            format!(
                "staged {} {:?}, error {:?}, disk changed {}",
                stage.staged,
                stage.tree,
                stage.error,
                stage.before != stage.after
            )
        })
    }

    /// Whether `path`, the path an invalid path error carries, is the entry's name
    /// [`untextual_name`] as text, each byte that is not text replaced.
    #[cfg(unix)]
    fn names_the_untextual_entry(path: &str) -> bool {
        path == untextual_name().to_string_lossy()
    }

    /// A stage that reads a directory holding an entry whose name is not text, a file or a
    /// directory, rejects it: a walk of the root with `--scan`, a stage of its tracked parent
    /// directory with `--scan`, and a stage of its new parent directory, which walks it with or
    /// without, each fail naming the entry, stage nothing and change nothing on disk.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_rejects_a_name_that_is_not_text() {
        if !untextual_names_stored() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Sub/a.txt", "a")];
            let mut wrong = Vec::new();
            for kind in [Untextual::File, Untextual::Directory] {
                for (under, given, scan) in [
                    ("Sub", "", true),
                    ("Sub", "Sub", true),
                    ("New", "New", false),
                    ("New", "New", true),
                ] {
                    let on_disk: Layout<'_> = &[("Sub/a.txt", "a"), ("New/n.txt", "n")];
                    let stage = stage_layout_with(
                        committed,
                        on_disk,
                        &[given],
                        stage::StageCaseChange::Error,
                        scan,
                        plain(),
                        |root| place_untextual(root, under, kind),
                    )
                    .await;
                    if let Some(instead) = not_rejected(&stage, committed) {
                        wrong.push(format!(
                            "{kind:?} in {under}, given {given:?}, scan {scan}: {instead}"
                        ));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A status scan of a working tree holding an entry whose name is not text, a file or a
    /// directory, in a tracked directory, fails naming the entry.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn status_scan_rejects_a_name_that_is_not_text() {
        if !untextual_names_stored() {
            return;
        }
        in_execution(async {
            let mut wrong = Vec::new();
            for kind in [Untextual::File, Untextual::Directory] {
                let fixture = layout_repository(&[("Sub/a.txt", "a")], &[("Sub/a.txt", "a")]).await;
                place_untextual(&fixture.path, "Sub", kind);
                let (current, staged, _) =
                    state::State::deserialize_current_and_staged(fixture.repository.clone())
                        .await
                        .expect("Failed to deserialize the states");
                let staged = staged.unwrap_or_else(|| current.clone());
                let scanned = test_scan_path_result(
                    fixture.repository.clone(),
                    staged,
                    current,
                    None,
                    lore_revision::fs::filesystem_provider::FilesystemDiffIntent::MarkDirty,
                )
                .await;
                match scanned {
                    Err(state::StateError::InvalidPath(invalid))
                        if names_the_untextual_entry(&invalid.path) => {}
                    other => wrong.push(format!(
                        "{kind:?}: {:?}",
                        other.map(|changes| test_reported(&changes))
                    )),
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A stage meeting an entry whose name is not text, a file or a directory, below either of
    /// two spellings of a tracked directory fails under every case option, staged from the root
    /// or given a file below each spelling, plain, forced and as a dry run, stages nothing, and
    /// merges or moves nothing on disk. Under `Keep` and `Rename` it fails for an invalid path
    /// naming the entry ([`not_rejected`]); under `Error` for the case difference, which it meets
    /// first.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_two_spellings_rejects_a_name_that_is_not_text() {
        if !spellings_coexist() || !untextual_names_stored() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "a")];
            let on_disk: Layout<'_> = &[("Dir_Net/A.txt", "a"), ("Dir_net/C.txt", "c")];
            let mut wrong = Vec::new();
            for kind in [Untextual::File, Untextual::Directory] {
                for under in ["Dir_Net", "Dir_net"] {
                    for case_change in CASE_OPTIONS {
                        for given in [&[""][..], &["Dir_Net/A.txt", "Dir_net/C.txt"]] {
                            for globals in [plain(), forced(), dry_run()] {
                                let stage = stage_layout_with(
                                    committed,
                                    on_disk,
                                    given,
                                    case_change,
                                    true,
                                    globals.clone(),
                                    |root| place_untextual(root, under, kind),
                                )
                                .await;
                                let instead =
                                    if matches!(case_change, stage::StageCaseChange::Error) {
                                        (stage.staged
                                            || stage.before != stage.after
                                            || stage.next != unchanged(committed))
                                        .then(|| {
                                            format!("staged {} {:?}", stage.staged, stage.tree)
                                        })
                                    } else {
                                        not_rejected(&stage, committed)
                                    };
                                if let Some(instead) = instead {
                                    wrong.push(format!(
                                        "{kind:?} in {under}, {case_change:?}, given {given:?}, \
                                         force {}, dry run {}: {instead}",
                                        globals.force, globals.dry_run
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A stage meeting an entry whose name is not text in a directory only one of two spellings
    /// of a tracked directory holds, below that spelling: under `Keep` and `Rename`, staged from
    /// the root, or as a dry run, the stage fails and stages nothing, and every file the working
    /// tree held is still held below one spelling or the other, with its content; the dry run
    /// moves nothing. The failure is an invalid path naming the entry.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_two_spellings_holding_a_name_that_is_not_text_deeper_loses_no_file() {
        if !spellings_coexist() || !untextual_names_stored() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "a")];
            let on_disk: Layout<'_> = &[("Dir_Net/A.txt", "a"), ("Dir_net/Sub/C.txt", "c")];
            let mut wrong = Vec::new();
            for case_change in [stage::StageCaseChange::Keep, stage::StageCaseChange::Rename] {
                for globals in [plain(), dry_run()] {
                    let stage = stage_layout_with(
                        committed,
                        on_disk,
                        &[""],
                        case_change,
                        true,
                        globals.clone(),
                        |root| place_untextual(root, "Dir_net/Sub", Untextual::File),
                    )
                    .await;
                    let named = matches!(
                        &stage.error,
                        Some(stage::StageError::InvalidPath(invalid))
                            if names_the_untextual_entry(&invalid.path)
                    );
                    if stage.staged
                        || !named
                        || (globals.dry_run > 0 && stage.before != stage.after)
                        || stage.next != unchanged(committed)
                        || files_by_folded_path(&stage.before) != files_by_folded_path(&stage.after)
                    {
                        wrong.push(format!(
                            "{case_change:?}, dry run {}: staged {} {:?}, before {:?}, after {:?}",
                            globals.dry_run,
                            stage.staged,
                            stage.tree,
                            stage.before.keys().collect::<Vec<_>>(),
                            stage.after.keys().collect::<Vec<_>>()
                        ));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// The files of `held`, a working tree as [`held_below`] reads it, each by its path folded to
    /// lowercase with its content, sorted: the same for a working tree whose directories were
    /// only respelled.
    #[cfg(unix)]
    fn files_by_folded_path(
        held: &std::collections::BTreeMap<String, Option<Vec<u8>>>,
    ) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<(String, Vec<u8>)> = held
            .iter()
            .filter_map(|(path, content)| {
                content
                    .clone()
                    .map(|content| (path.to_lowercase(), content))
            })
            .collect();
        files.sort();
        files
    }

    /// Under `Keep`, a stage of the root over a tracked directory the working tree holds empty
    /// under the tree's spelling and, under another, holding a file and an entry whose name is not
    /// text: the rename onto the empty directory moves the other spelling, and the stage then
    /// fails for an invalid path naming the entry, stages nothing and loses no file. The dry run
    /// fails the same way and moves nothing.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_keep_case_merge_onto_an_empty_spelling_rejects_a_name_that_is_not_text() {
        if !spellings_coexist() || !untextual_names_stored() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "a")];
            let on_disk: Layout<'_> = &[("Dir_Net/", ""), ("Dir_net/C.txt", "c")];
            let mut wrong = Vec::new();
            for globals in [plain(), dry_run()] {
                let stage = stage_layout_with(
                    committed,
                    on_disk,
                    &[""],
                    stage::StageCaseChange::Keep,
                    true,
                    globals.clone(),
                    |root| place_untextual(root, "Dir_net", Untextual::File),
                )
                .await;
                let named = matches!(
                    &stage.error,
                    Some(stage::StageError::InvalidPath(invalid))
                        if names_the_untextual_entry(&invalid.path)
                );
                let moved_only_in_a_dry_run = globals.dry_run > 0 && stage.before != stage.after;
                if stage.staged
                    || !named
                    || moved_only_in_a_dry_run
                    || stage.next != unchanged(committed)
                    || files_by_folded_path(&stage.before) != files_by_folded_path(&stage.after)
                {
                    wrong.push(format!(
                        "dry run {}: staged {} {:?}, error {:?}, before {:?}, after {:?}",
                        globals.dry_run,
                        stage.staged,
                        stage.tree,
                        stage.error,
                        stage.before.keys().collect::<Vec<_>>(),
                        stage.after.keys().collect::<Vec<_>>()
                    ));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// Two spellings of the name of a temporary file ([`TEMP_FILE_EXTENSION`]), with other content
    /// or the same, beside a tracked file: under every case option a stage of the root, plain,
    /// forced and as a dry run, succeeds, stages nothing of them and leaves both on disk, as the
    /// walk passes over such a name.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_two_spellings_of_a_temporary_file_leaves_them_alone() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let temporary = |spelled: &str| format!("{spelled}{TEMP_FILE_EXTENSION}");
            let (upper, lower) = (temporary("Part.bin"), temporary("part.bin"));
            let committed: Layout<'_> = &[("Other.txt", "o")];
            let apart: Layout<'_> = &[("Other.txt", "o"), (&upper, "one"), (&lower, "two")];
            let alike: Layout<'_> = &[("Other.txt", "o"), (&upper, "one"), (&lower, "one")];
            let mut wrong = Vec::new();
            for on_disk in [apart, alike] {
                for case_change in CASE_OPTIONS {
                    for globals in [plain(), forced(), dry_run()] {
                        let stage = stage_layout(
                            committed,
                            on_disk,
                            &[""],
                            case_change,
                            true,
                            globals.clone(),
                        )
                        .await;
                        if !stage.staged
                            || stage.before != stage.after
                            || stage.tree.iter().any(|(path, _)| path != "Other.txt")
                        {
                            wrong.push(format!(
                                "{:?}, {case_change:?}, force {}, dry run {}: staged {} {:?}, \
                                 error {:?}, disk changed {}",
                                on_disk[2],
                                globals.force,
                                globals.dry_run,
                                stage.staged,
                                stage.tree,
                                stage.error,
                                stage.before != stage.after
                            ));
                        }
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A symbolic link whose own name is not text, to a file or dangling, below either of two
    /// spellings of a tracked directory, is no entry a listing describes: under `Keep` and
    /// `Rename` a stage of the root merges the two, moving the link with the rest, and stages the
    /// files below the spelling taken, and a dry run stages the same and moves nothing.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_two_spellings_holding_a_link_named_in_no_text_merges_them() {
        if !spellings_coexist() || !untextual_names_stored() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "a"), ("Other.txt", "o")];
            let on_disk: Layout<'_> = &[
                ("Dir_Net/A.txt", "a"),
                ("Dir_net/C.txt", "c"),
                ("Other.txt", "o"),
            ];
            let mut wrong = Vec::new();
            for under in ["Dir_Net", "Dir_net"] {
                for target in ["../Other.txt", "../Missing.txt"] {
                    for case_change in
                        [stage::StageCaseChange::Keep, stage::StageCaseChange::Rename]
                    {
                        let taken = match case_change {
                            stage::StageCaseChange::Rename => "Dir_net",
                            _ => "Dir_Net",
                        };
                        let link = |root: &std::path::Path| {
                            std::os::unix::fs::symlink(
                                target,
                                root.join(under).join(untextual_name()),
                            )
                            .expect("create the link");
                        };
                        let dry = stage_layout_with(
                            committed,
                            on_disk,
                            &[""],
                            case_change,
                            true,
                            dry_run(),
                            link,
                        )
                        .await;
                        let real = stage_layout_with(
                            committed,
                            on_disk,
                            &[""],
                            case_change,
                            true,
                            plain(),
                            link,
                        )
                        .await;
                        let tree = layout_of(&[
                            (&format!("{taken}/A.txt"), "-"),
                            (&format!("{taken}/C.txt"), "A"),
                            ("Other.txt", "-"),
                        ]);
                        let held: Vec<String> = [
                            taken.to_owned(),
                            format!("{taken}/A.txt"),
                            format!("{taken}/C.txt"),
                            format!("{taken}/{}", untextual_name().to_string_lossy()),
                            "Other.txt".to_owned(),
                        ]
                        .into_iter()
                        .collect::<std::collections::BTreeSet<_>>()
                        .into_iter()
                        .collect();
                        if !real.staged
                            || real.tree != tree
                            || real.after.keys().cloned().collect::<Vec<_>>() != held
                            || (dry.staged, &dry.tree) != (real.staged, &real.tree)
                            || dry.before != dry.after
                        {
                            wrong.push(format!(
                                "{under}, {target}, {case_change:?}: staged {} {:?}, error {:?}, \
                                 dry run staged {} {:?}, error {:?}, dry run changed {}, held {:?}",
                                real.staged,
                                real.tree,
                                real.error,
                                dry.staged,
                                dry.tree,
                                dry.error,
                                dry.before != dry.after,
                                real.after.keys().collect::<Vec<_>>()
                            ));
                        }
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A stage of the root over two spellings of a tracked directory that both hold a directory
    /// the ignore file excludes, one of them holding there an entry whose name is not text: under
    /// `Keep` and `Rename`, real and dry run, the stage fails for an invalid path naming the entry,
    /// stages nothing and moves nothing, as the check of a merge's names descends into every
    /// directory both spellings hold.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_of_two_spellings_rejects_a_name_that_is_not_text_in_an_ignored_directory() {
        if !spellings_coexist() || !untextual_names_stored() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[(".loreignore", "cache/\n"), ("Dir_Net/A.txt", "a")];
            let on_disk: Layout<'_> = &[
                (".loreignore", "cache/\n"),
                ("Dir_Net/A.txt", "a"),
                ("Dir_Net/cache/x", "x"),
                ("Dir_net/cache/", ""),
                ("Dir_net/C.txt", "c"),
            ];
            let mut wrong = Vec::new();
            for case_change in [stage::StageCaseChange::Keep, stage::StageCaseChange::Rename] {
                for globals in [plain(), dry_run()] {
                    let stage = stage_layout_with(
                        committed,
                        on_disk,
                        &[""],
                        case_change,
                        true,
                        globals.clone(),
                        |root| place_untextual(root, "Dir_net/cache", Untextual::File),
                    )
                    .await;
                    if let Some(instead) = not_rejected(&stage, committed) {
                        wrong.push(format!(
                            "{case_change:?}, dry run {}: {instead}",
                            globals.dry_run
                        ));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A scan over two spellings of a tracked name, under each intent that does not stage, each
    /// layout scanned five times: the entry spelled as the tracked child stands for it and the
    /// other spelling is untracked, what it holds reported as added at its path on disk where the
    /// intent reports untracked entries and left out where it reports tracked ones alone, the
    /// other spelling of a directory itself reported as nothing. A directory, a file, and a directory
    /// whose other spelling holds a file of the tracked file's name. An entry spelled otherwise
    /// with none spelled as the child stands for it, reported as moved, also where a symbolic
    /// link holds the child's spelling, as a listing holds no link.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn status_scan_of_two_spellings_takes_the_entry_spelled_as_the_tracked_child() {
        use lore_revision::fs::filesystem_provider::FilesystemDiffIntent;
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let directory: Layout<'_> = &[("Dir_Net/A.txt", "a")];
            let layouts: [(&str, Layout<'_>, Layout<'_>, bool); 5] = [
                (
                    "directory",
                    directory,
                    &[("Dir_Net/A.txt", "a changed"), ("Dir_net/C.txt", "c")],
                    false,
                ),
                (
                    "file",
                    &[("Guide.txt", "g")],
                    &[("Guide.txt", "g changed"), ("guide.txt", "x")],
                    false,
                ),
                (
                    "same name below",
                    directory,
                    &[("Dir_Net/A.txt", "a"), ("Dir_net/A.txt", "b")],
                    false,
                ),
                ("lone", directory, &[("Dir_net/A.txt", "a")], false),
                ("link", directory, &[("Dir_net/A.txt", "a")], true),
            ];
            let reported_as = |label: &str,
                               intent: FilesystemDiffIntent|
             -> &'static [(&'static str, &'static str)] {
                let tracked_only = matches!(intent, FilesystemDiffIntent::ReportTracked);
                match (label, tracked_only) {
                    ("directory", false) => &[("A", "Dir_net/C.txt"), ("M", "Dir_Net/A.txt")],
                    ("directory", true) => &[("M", "Dir_Net/A.txt")],
                    ("file", false) => &[("A", "guide.txt"), ("M", "Guide.txt")],
                    ("file", true) => &[("M", "Guide.txt")],
                    ("same name below", false) => &[("A", "Dir_net/A.txt")],
                    ("same name below", true) => &[],
                    _ => &[("V", "Dir_net")],
                }
            };
            let mut wrong = Vec::new();
            for (label, committed, on_disk, linked) in layouts {
                for intent in [
                    FilesystemDiffIntent::Report,
                    FilesystemDiffIntent::ReportTracked,
                    FilesystemDiffIntent::MarkDirty,
                ] {
                    for _ in 0..5 {
                        let fixture = layout_repository(committed, on_disk).await;
                        #[cfg(unix)]
                        if linked {
                            std::os::unix::fs::symlink("Dir_net", fixture.path.join("Dir_Net"))
                                .expect("Failed to create the link");
                        }
                        #[cfg(not(unix))]
                        if linked {
                            continue;
                        }
                        let (current, staged, _) = state::State::deserialize_current_and_staged(
                            fixture.repository.clone(),
                        )
                        .await
                        .expect("Failed to deserialize the states");
                        let staged = staged.unwrap_or_else(|| current.clone());
                        let mut reported = test_reported(
                            &test_scan_with_intent(
                                fixture.repository.clone(),
                                staged,
                                current,
                                intent,
                            )
                            .await,
                        );
                        reported.sort();
                        let expected: Vec<(String, String)> = reported_as(label, intent)
                            .iter()
                            .map(|(action, path)| ((*action).to_string(), (*path).to_string()))
                            .collect();
                        if reported != expected {
                            wrong.push(format!("{label}, {intent:?}: {reported:?}"));
                        }
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// Each directory of the instance's staged tree, the dirty marks a scan saved among it, that
    /// holds two nodes of one folded name, as the directory's path and the two names, sorted.
    async fn saved_tree_twins(repository: &Arc<RepositoryContext>) -> Vec<String> {
        let (current, staged, _) = state::State::deserialize_current_and_staged(repository.clone())
            .await
            .expect("Failed to deserialize the states");
        let state = staged.unwrap_or(current);
        let mut twins = Vec::new();
        let mut stack = vec![(node::ROOT_NODE, String::new())];
        while let Some((parent, prefix)) = stack.pop() {
            let mut seen: Vec<(u64, String)> = Vec::new();
            for child in state
                .node_children(repository.clone(), parent)
                .await
                .expect("Failed to read children")
            {
                let name = state
                    .node_name_clone(repository.clone(), child)
                    .await
                    .expect("Failed to read a node name");
                let node = state
                    .node(repository.clone(), child)
                    .await
                    .expect("Failed to read a node");
                if let Some((_, other)) = seen.iter().find(|(hash, _)| *hash == node.name_hash) {
                    twins.push(format!("{prefix}: {other} {name}"));
                }
                if node.is_directory() {
                    stack.push((child, format!("{prefix}{name}/")));
                }
                seen.push((node.name_hash, name));
            }
        }
        twins.sort();
        twins
    }

    /// A repository opened as the command line opens it, so a status of it finds its branch, with
    /// `committed` committed and the working tree replaced with `on_disk`.
    async fn status_layout_repository(
        committed: Layout<'_>,
        on_disk: Layout<'_>,
    ) -> (Arc<RepositoryContext>, TempDir) {
        let tempdir = generate_tempdir();
        let path = tempdir.to_path_buf();
        let branch_id = lore_revision::lore::BranchId::from(uuid::Uuid::now_v7());
        let write_token = repository::RepositoryWriteToken::acquire(path.as_path()).await;
        repository::create_local(
            path.as_path(),
            &write_token,
            RepositoryId::from(uuid::Uuid::now_v7()),
            branch_id,
            branch::DEFAULT_DEFAULT_NAME.to_string(),
            repository::RepositoryConfig::default(),
            false,
        )
        .await
        .expect("Failed to initialize repository");
        write_layout(&path, committed);
        let repository = repository::load_and_connect_with_token(
            path.as_path(),
            repository::RepositoryAccess::ReadWrite,
            Some(write_token),
        )
        .await
        .expect("Failed to open the repository");
        instance::store_current_anchor_branch(&repository, branch_id)
            .await
            .expect("Failed to store anchor branch");
        stage_paths(&repository, &path, &["."], true, false).await;
        commit::commit_boxed(
            repository.clone(),
            repository
                .try_write_token()
                .expect("The repository was opened for writing"),
            CommitOptions::new("Initial".to_string()),
        )
        .await
        .expect("Commit failed");
        clear_working_tree(&path);
        write_layout(&path, on_disk);
        (repository, tempdir)
    }

    /// [`status_layout_repository`] scanned by `scans` statuses, then staged at the root from the
    /// dirty marks under `case_change` with `globals`: what the stage left, and the twins the
    /// saved tree holds then ([`saved_tree_twins`]).
    async fn stage_after_scans(
        committed: Layout<'_>,
        on_disk: Layout<'_>,
        scans: usize,
        case_change: stage::StageCaseChange,
        globals: LoreGlobalArgs,
    ) -> (CaseStage, Vec<String>) {
        let (repository, _dir) = status_layout_repository(committed, on_disk).await;
        for _ in 0..scans {
            test_status_events_at(repository.clone(), None, true).await;
        }
        let root = repository.require_path().expect("a path").to_path_buf();
        let before = held_below(&root);
        let staged = LORE_CONTEXT
            .scope(
                test_execution_with(globals),
                file::stage::stage(
                    repository.clone(),
                    repository.try_write_token().expect("writable"),
                    LoreArray::from_vec(vec![LoreString::from(&root)]),
                    StageOptions {
                        case_change,
                        ..Default::default()
                    },
                ),
            )
            .await;
        let tree = match &staged {
            Ok(signature) => staged_layout(&repository, *signature).await,
            Err(_) => Vec::new(),
        };
        let twins = saved_tree_twins(&repository).await;
        (
            CaseStage {
                staged: staged.is_ok(),
                error: staged.err(),
                tree,
                next: next_layout(&repository).await,
                before,
                after: held_below(&root),
            },
            twins,
        )
    }

    /// The layouts of two spellings of a tracked name a scan records below the tracked node: a
    /// new file below the other spelling of a directory, beside a changed and an unchanged tracked
    /// file; the same nested below a tracked directory; a new file below a tracked directory the
    /// other spelling holds too; and a tracked file the other spelling alone holds.
    const RECORDED_BELOW: [(&str, Layout<'static>, Layout<'static>); 5] = [
        (
            "changed",
            &[("Dir_Net/A.txt", "a")],
            &[("Dir_Net/A.txt", "a changed"), ("Dir_net/C.txt", "c")],
        ),
        (
            "unchanged",
            &[("Dir_Net/A.txt", "a")],
            &[("Dir_Net/A.txt", "a"), ("Dir_net/C.txt", "c")],
        ),
        (
            "nested",
            &[("Top/Dir_Net/A.txt", "a")],
            &[("Top/Dir_Net/A.txt", "a"), ("Top/Dir_net/C.txt", "c")],
        ),
        (
            "below both",
            &[("Dir_Net/Sub/A.txt", "a")],
            &[("Dir_Net/Sub/A.txt", "a"), ("Dir_net/Sub/C.txt", "c")],
        ),
        (
            "tracked below the other",
            &[("Dir_Net/A.txt", "a"), ("Dir_Net/B.txt", "b")],
            &[("Dir_Net/A.txt", "a"), ("Dir_net/B.txt", "b")],
        ),
    ];

    /// Status scans of two spellings of a tracked name, three in a row, each layout of
    /// [`RECORDED_BELOW`], a second spelling of a tracked file, and two spellings of a tracked
    /// directory neither of which is the tree's: each scan reports what the first reports, and
    /// after each, and after a stage of the root under each case option that follows them, no
    /// directory of the saved tree holds two nodes of one folded name.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn scans_over_two_spellings_save_one_node_of_each_folded_name() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let others: [(&str, Layout<'_>, Layout<'_>); 2] = [
                (
                    "file",
                    &[("Guide.txt", "g")],
                    &[("Guide.txt", "g changed"), ("guide.txt", "x")],
                ),
                (
                    "neither the tree's",
                    &[("Dir_Net/A.txt", "a")],
                    &[("DIR_NET/A.txt", "a"), ("dir_net/A.txt", "a")],
                ),
            ];
            let mut wrong = Vec::new();
            for (label, committed, on_disk) in RECORDED_BELOW.into_iter().chain(others) {
                let (repository, _dir) = status_layout_repository(committed, on_disk).await;
                let mut first = None;
                for scan in 0..3 {
                    let mut reported = test_status_events_at(repository.clone(), None, true).await;
                    reported.sort_by(|lhs, rhs| lhs.0.cmp(&rhs.0));
                    let twins = saved_tree_twins(&repository).await;
                    if !twins.is_empty() {
                        wrong.push(format!("{label}, scan {scan}: {twins:?}"));
                    }
                    match &first {
                        None => first = Some(reported),
                        Some(first) if *first != reported => {
                            wrong
                                .push(format!("{label}, scan {scan}: {reported:?}, not {first:?}"));
                        }
                        Some(_) => {}
                    }
                }
                for case_change in CASE_OPTIONS {
                    let (_, twins) =
                        stage_after_scans(committed, on_disk, 1, case_change, plain()).await;
                    if !twins.is_empty() {
                        wrong.push(format!("{label}, stage {case_change:?}: {twins:?}"));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// Where a stage of the root from the dirty marks, after one status scan or two, of each of
    /// `layouts`, under each case option, real and dry run, does other than a stage of the root
    /// that walks does in an instance of its own: what it staged, whether it failed, and what it
    /// left on disk, a dry run changing nothing there.
    async fn stage_after_scans_unlike_walks(
        layouts: &[(&str, Layout<'_>, Layout<'_>)],
    ) -> Vec<String> {
        let mut wrong = Vec::new();
        for (label, committed, on_disk) in layouts {
            for case_change in CASE_OPTIONS {
                let walked =
                    stage_layout(committed, on_disk, &[""], case_change, true, plain()).await;
                for scans in [1, 2] {
                    for globals in [plain(), dry_run()] {
                        let (marked, _) = stage_after_scans(
                            committed,
                            on_disk,
                            scans,
                            case_change,
                            globals.clone(),
                        )
                        .await;
                        let on_disk_right = if globals.dry_run == 0 {
                            files_on_disk(&marked) == files_on_disk(&walked)
                        } else {
                            marked.before == marked.after
                        };
                        if (marked.staged, &marked.tree) != (walked.staged, &walked.tree)
                            || !on_disk_right
                        {
                            wrong.push(format!(
                                "{label}, {case_change:?}, {scans} scans, dry run {}: {:?} {:?} \
                                 on disk {:?}, walked {:?} {:?} on disk {:?}",
                                globals.dry_run,
                                marked.staged,
                                marked.tree,
                                files_on_disk(&marked),
                                walked.staged,
                                walked.tree,
                                files_on_disk(&walked)
                            ));
                        }
                    }
                }
            }
        }
        wrong
    }

    /// A stage of the root from the dirty marks, after one status scan or two, of each layout of
    /// [`RECORDED_BELOW`], under each case option, real and dry run, stages what a stage of the
    /// root that walks stages in an instance of its own, fails where it fails, and leaves the
    /// working tree as it does; a dry run changes nothing on disk.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_after_a_scan_of_two_spellings_stages_what_a_walk_stages() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let wrong = stage_after_scans_unlike_walks(&RECORDED_BELOW).await;
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A tracked file, a tracked directory, a directory one level down, and a tracked directory
    /// holding another, each the working tree holds under another spelling alone, its content
    /// unchanged: a stage of the root from the
    /// dirty marks after a status scan, under each case option, real and dry run, does what a
    /// stage of the root that walks does: `Rename` stages the move, `Keep` renames the entry on
    /// disk to the tree's spelling, `Error` fails.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_after_a_scan_of_a_respelled_tracked_entry_stages_what_a_walk_stages() {
        in_execution(async {
            let layouts: [(&str, Layout<'_>, Layout<'_>); 4] = [
                ("file", &[("Guide.txt", "g")], &[("guide.txt", "g")]),
                (
                    "directory",
                    &[("Dir_Net/A.txt", "a")],
                    &[("DIR_NET/A.txt", "a")],
                ),
                (
                    "directory below",
                    &[("Top/Dir_Net/A.txt", "a"), ("Top/k.txt", "k")],
                    &[("Top/DIR_NET/A.txt", "a"), ("Top/k.txt", "k")],
                ),
                (
                    "nested directory",
                    &[("Dir_Net/A.txt", "a"), ("Dir_Net/Sub/B.txt", "b")],
                    &[("DIR_NET/A.txt", "a"), ("DIR_NET/Sub/B.txt", "b")],
                ),
            ];
            let wrong = stage_after_scans_unlike_walks(&layouts).await;
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A scan of a directory holding a second spelling of a tracked file and of a tracked
    /// directory, marking and reporting alike, listing through the operation, reads directories,
    /// for their entries or for spellings, as often as a scan of it holding neither, but for the
    /// other spelling of the directory, which it lists once: what an entry spelled otherwise
    /// stands for is settled against the listing the walk read.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn scan_of_two_spellings_reads_the_directory_no_more_than_one_without() {
        use lore_revision::fs::filesystem_provider::FilesystemDiffIntent;
        use lore_revision::fs::filesystem_provider::FilesystemDiffTree;
        use lore_revision::fs::filesystem_provider::FilesystemProvider;
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Top/Dir_Net/A.txt", "a"), ("Top/Guide.txt", "g")];
            let respelled: Layout<'_> = &[
                ("Top/Dir_Net/A.txt", "a"),
                ("Top/Dir_net/C.txt", "c"),
                ("Top/Guide.txt", "g"),
                ("Top/guide.txt", "x"),
            ];
            for intent in [
                FilesystemDiffIntent::Report,
                FilesystemDiffIntent::MarkDirty,
            ] {
                let mut reads = Vec::new();
                for on_disk in [committed, respelled] {
                    let fixture = layout_repository(committed, on_disk).await;
                    let (current, staged, _) =
                        state::State::deserialize_current_and_staged(fixture.repository.clone())
                            .await
                            .expect("Failed to deserialize the states");
                    let staged = staged.unwrap_or_else(|| current.clone());
                    let operation = FilesystemProvider::begin_operation(
                        fixture.repository.file_system().as_ref(),
                    )
                    .await
                    .expect("Failed to start filesystem operation");
                    operation.set_listing_through_operation(true);
                    let mut stream = state::diff_filesystem(
                        &operation,
                        FilesystemDiffTree {
                            repository: fixture.repository.clone(),
                            state: staged,
                        },
                        FilesystemDiffTree {
                            repository: fixture.repository.clone(),
                            state: current,
                        },
                        None,
                        lore_revision::filter::FilterMode::Full,
                        intent,
                        Arc::new(Vec::new()),
                    )
                    .await
                    .expect("Failed to diff filesystem");
                    while stream.next().await.is_some() {}
                    stream.finish().await.expect("Failed to diff filesystem");
                    reads.push(operation.directory_reads());
                    operation
                        .finalize()
                        .await
                        .expect("Failed to finish filesystem operation");
                }
                assert_eq!(reads[0] + 1, reads[1], "directory reads under {intent:?}");
            }
        })
        .await;
    }

    /// Three layouts where the tracked entry is on disk under its own spelling beside another
    /// spelling a scan saves nothing for: a second spelling of a tracked file, a file both
    /// spellings of a tracked directory hold, and a file spelled as another spelling of a tracked
    /// directory, each other spelling with the tracked content. A status scan reports the other
    /// spelling as added. A stage of the root from the dirty marks after it, real and dry run,
    /// under each case option, does not settle it: it stages the tracked entry unchanged and
    /// leaves both spellings on disk. A stage of the root that walks applies the case option:
    /// `Keep` drops the other spelling, `Rename` takes it, `Error` fails, and a file against a
    /// directory fails under each.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_without_a_scan_leaves_a_spelling_the_scan_saves_nothing_for() {
        use lore_revision::interface::LoreFileAction;
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let layouts: [(&str, Layout<'_>, Layout<'_>, &str); 3] = [
                (
                    "file",
                    &[("Guide.txt", "g")],
                    &[("Guide.txt", "g"), ("guide.txt", "g")],
                    "guide.txt",
                ),
                (
                    "file below both",
                    &[("Dir_Net/A.txt", "a")],
                    &[("Dir_Net/A.txt", "a"), ("Dir_net/A.txt", "a")],
                    "Dir_net/A.txt",
                ),
                (
                    "file for a directory",
                    &[("Dir_Net/A.txt", "a")],
                    &[("Dir_Net/A.txt", "a"), ("Dir_net", "a")],
                    "Dir_net",
                ),
            ];
            let mut wrong = Vec::new();
            for (label, committed, on_disk, other) in layouts {
                let (repository, _dir) = status_layout_repository(committed, on_disk).await;
                let reported = test_status_events_at(repository, None, true).await;
                let added: Vec<(String, LoreFileAction)> = reported
                    .into_iter()
                    .map(|(path, action, _)| (path, action))
                    .collect();
                if added != [(other.to_string(), LoreFileAction::Add)] {
                    wrong.push(format!("{label}, scan: {added:?}"));
                }
                for case_change in CASE_OPTIONS {
                    for globals in [plain(), dry_run()] {
                        let (marked, _) =
                            stage_after_scans(committed, on_disk, 1, case_change, globals.clone())
                                .await;
                        if !marked.staged
                            || marked.tree != unchanged(committed)
                            || marked.before != marked.after
                        {
                            wrong.push(format!(
                                "{label}, {case_change:?}, dry run {}, from the marks: {} {:?} {:?}",
                                globals.dry_run,
                                marked.staged,
                                marked.tree,
                                marked.on_disk()
                            ));
                        }
                    }
                    let walked =
                        stage_layout(committed, on_disk, &[""], case_change, true, plain()).await;
                    let right = match (label, case_change) {
                        (_, stage::StageCaseChange::Error) | ("file for a directory", _) => {
                            !walked.staged && walked.before == walked.after
                        }
                        (_, stage::StageCaseChange::Keep) => {
                            walked.staged
                                && walked.tree == unchanged(committed)
                                && files_on_disk(&walked) == expected_on_disk(committed)
                        }
                        ("file", stage::StageCaseChange::Rename) => {
                            walked.staged
                                && walked.tree == layout_of(&[("guide.txt", "R")])
                                && files_on_disk(&walked) == expected_on_disk(&[("guide.txt", "g")])
                        }
                        (_, stage::StageCaseChange::Rename) => {
                            walked.staged
                                && walked.tree == layout_of(&[("Dir_net/A.txt", "-")])
                                && files_on_disk(&walked)
                                    == expected_on_disk(&[("Dir_net/A.txt", "a")])
                        }
                    };
                    if !right {
                        wrong.push(format!(
                            "{label}, {case_change:?}, walked: {} {:?} {:?}",
                            walked.staged,
                            walked.tree,
                            walked.on_disk()
                        ));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// New entries of one directory that share a folded name, nothing tracked under it: two files,
    /// two files inside a new directory, two new directories, and three files. After one status
    /// scan and after two, no directory of the saved tree holds two nodes of one folded name, each
    /// scan reports what the first does, and every spelling on disk is reported as added.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn scans_over_new_spellings_save_one_node_of_each_folded_name() {
        use lore_revision::interface::LoreFileAction;
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Keep.txt", "k")];
            let layouts: [(&str, Layout<'_>); 4] = [
                (
                    "files",
                    &[("Keep.txt", "k"), ("y.txt", "1"), ("Y.txt", "2")],
                ),
                (
                    "files in a new directory",
                    &[("Keep.txt", "k"), ("New/x.txt", "1"), ("New/X.txt", "2")],
                ),
                (
                    "directories",
                    &[("Keep.txt", "k"), ("New/a.txt", "1"), ("new/b.txt", "2")],
                ),
                (
                    "three files",
                    &[
                        ("Keep.txt", "k"),
                        ("ab.txt", "1"),
                        ("AB.txt", "2"),
                        ("Ab.txt", "3"),
                    ],
                ),
            ];
            let mut wrong = Vec::new();
            for (label, on_disk) in layouts {
                let (repository, _dir) = status_layout_repository(committed, on_disk).await;
                let mut first = None;
                for scan in 0..2 {
                    let mut reported = test_status_events_at(repository.clone(), None, true).await;
                    reported.sort_by(|lhs, rhs| lhs.0.cmp(&rhs.0));
                    let twins = saved_tree_twins(&repository).await;
                    if !twins.is_empty() {
                        wrong.push(format!("{label}, scan {scan}: {twins:?}"));
                    }
                    for (path, _) in on_disk.iter().filter(|(path, _)| *path != "Keep.txt") {
                        if !reported
                            .iter()
                            .any(|(at, action, _)| at == path && *action == LoreFileAction::Add)
                        {
                            wrong.push(format!(
                                "{label}, scan {scan}: {path} not added in {reported:?}"
                            ));
                        }
                    }
                    match &first {
                        None => first = Some(reported),
                        Some(first) if *first != reported => {
                            wrong
                                .push(format!("{label}, scan {scan}: {reported:?}, not {first:?}"));
                        }
                        Some(_) => {}
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A working tree holding each tracked entry of [`NAMED_BESIDE_COMMITTED`] under the tree's
    /// spelling and beside it another spelling: a directory at the root and one level down, each
    /// holding a new file and not the tracked one, and a file.
    const NAMED_BESIDE_ON_DISK: Layout<'static> = &[
        ("Dir_Net/A.txt", "a"),
        ("Dir_net/C.txt", "c"),
        ("Guide.txt", "g"),
        ("guide.txt", "other"),
        ("Sub/Dir_Net/A.txt", "a"),
        ("Sub/Dir_net/D.txt", "d"),
    ];

    /// The tree [`NAMED_BESIDE_ON_DISK`] stands beside.
    const NAMED_BESIDE_COMMITTED: Layout<'static> = &[
        ("Dir_Net/A.txt", "a"),
        ("Guide.txt", "g"),
        ("Sub/Dir_Net/A.txt", "a"),
    ];

    /// The paths given in another spelling than the tree's, beside the tree's spelling on disk.
    const NAMED_BESIDE_PATHS: [&str; 4] = ["Dir_net", "Dir_net/C.txt", "guide.txt", "Sub/Dir_net"];

    /// Where a scan or a dirty mark of `given` in an instance of [`NAMED_BESIDE_COMMITTED`] over
    /// [`NAMED_BESIDE_ON_DISK`] leaves a tracked file reported or saved as deleted while the
    /// working tree holds it under the tree's spelling, or two nodes of one folded name in a
    /// directory, and where a stage of the root without `--scan` after it stages a deletion.
    async fn named_beside_wrong(given: &str, dirty: bool) -> Vec<String> {
        use lore_revision::interface::LoreFileAction;
        let (repository, _dir) =
            status_layout_repository(NAMED_BESIDE_COMMITTED, NAMED_BESIDE_ON_DISK).await;
        let root = repository.require_path().expect("a path").to_path_buf();
        let mut wrong = Vec::new();
        if dirty {
            file::dirty::dirty(
                repository.clone(),
                LoreArray::from_vec(vec![LoreString::from(&root.join(given))]),
            )
            .await
            .expect("mark the path dirty");
        } else {
            let reported =
                test_status_events_at(repository.clone(), Some(vec![relative_path(given)]), true)
                    .await;
            for (path, action, _) in &reported {
                if *action == LoreFileAction::Delete {
                    wrong.push(format!("{given}: scan reports {path} deleted"));
                }
            }
        }
        let twins = saved_tree_twins(&repository).await;
        if !twins.is_empty() {
            wrong.push(format!("{given}: {twins:?}"));
        }
        let (_, staged, _) = state::State::deserialize_current_and_staged(repository.clone())
            .await
            .expect("Failed to deserialize the states");
        if let Some(staged) = staged {
            let mut stack = vec![(node::ROOT_NODE, String::new())];
            while let Some((parent, prefix)) = stack.pop() {
                for child in staged
                    .node_children(repository.clone(), parent)
                    .await
                    .expect("Failed to read children")
                {
                    let name = staged
                        .node_name_clone(repository.clone(), child)
                        .await
                        .expect("Failed to read a node name");
                    let node = staged
                        .node(repository.clone(), child)
                        .await
                        .expect("Failed to read a node");
                    if node.is_dirty_delete() {
                        wrong.push(format!("{given}: {prefix}{name} saved as deleted"));
                    }
                    if node.is_directory() {
                        stack.push((child, format!("{prefix}{name}/")));
                    }
                }
            }
        }
        let staged = file::stage::stage(
            repository.clone(),
            repository.try_write_token().expect("writable"),
            LoreArray::from_vec(vec![LoreString::from(&root)]),
            StageOptions::default(),
        )
        .await;
        if let Ok(signature) = staged {
            let tree = staged_layout(&repository, signature).await;
            for (path, action) in tree {
                if action == "D" {
                    wrong.push(format!("{given}: stage after it stages {path} deleted"));
                }
            }
        }
        wrong
    }

    /// A status scan and a dirty mark of a path given in another spelling than the tree's, while
    /// the working tree holds the tree's spelling too, each path of [`NAMED_BESIDE_PATHS`]: no
    /// tracked file is reported or saved as deleted, no directory of the saved tree holds two
    /// nodes of one folded name, and a stage of the root without `--scan` after it stages no
    /// deletion.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn scan_and_dirty_of_a_path_in_another_spelling_beside_the_trees_delete_nothing() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let mut wrong = Vec::new();
            for given in NAMED_BESIDE_PATHS {
                for dirty in [false, true] {
                    wrong.extend(named_beside_wrong(given, dirty).await);
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A status scan and a dirty mark of a path in another spelling of a tracked directory, beside
    /// the tree's spelling, that is a symbolic link to a directory outside the working tree: the
    /// link is not followed, as a scan of the root passes over it, so nothing it holds is reported
    /// or saved below the tracked directory.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn scan_and_dirty_of_a_path_in_another_spelling_follow_no_symbolic_link() {
        use lore_revision::interface::LoreFileAction;
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let outside = generate_tempdir();
            std::fs::write(outside.child("X.txt"), "x").expect("write a file");
            let mut wrong = Vec::new();
            for dirty in [false, true] {
                let (repository, _dir) = status_layout_repository(
                    &[("Dir_Net/Sub/A.txt", "a")],
                    &[("Dir_Net/Sub/A.txt", "a"), ("Dir_net/K.txt", "k")],
                )
                .await;
                let root = repository.require_path().expect("a path").to_path_buf();
                std::os::unix::fs::symlink(&outside, root.join("Dir_net/Sub"))
                    .expect("Failed to create the link");
                if dirty {
                    file::dirty::dirty(
                        repository.clone(),
                        LoreArray::from_vec(vec![LoreString::from(&root.join("Dir_net/Sub"))]),
                    )
                    .await
                    .expect("mark the path dirty");
                } else {
                    let reported = test_status_events_at(
                        repository.clone(),
                        Some(vec![relative_path("Dir_net/Sub")]),
                        true,
                    )
                    .await;
                    if reported
                        .iter()
                        .any(|(_, action, _)| *action == LoreFileAction::Add)
                    {
                        wrong.push(format!("scan reports {reported:?}"));
                    }
                }
                let (current, staged, _) =
                    state::State::deserialize_current_and_staged(repository.clone())
                        .await
                        .expect("Failed to deserialize the states");
                let state = staged.unwrap_or(current);
                for directory in
                    children_named(&repository, &state, node::ROOT_NODE, "Dir_Net").await
                {
                    for sub in children_named(&repository, &state, directory, "Sub").await {
                        if !children_named(&repository, &state, sub, "X.txt")
                            .await
                            .is_empty()
                        {
                            wrong.push(format!("dirty {dirty}: Dir_Net/Sub/X.txt saved"));
                        }
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A walk that reports tracked changes alone, given a path in another spelling than the
    /// tree's while the working tree holds the tree's spelling too, a directory, a file below it
    /// and a file, each other spelling holding other content: it reports nothing, as the walk of
    /// the root leaves the other spellings out.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn tracked_walk_of_a_path_in_another_spelling_beside_the_trees_reports_nothing() {
        use lore_revision::fs::filesystem_provider::FilesystemDiffIntent;
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "a"), ("Guide.txt", "g")];
            let on_disk: Layout<'_> = &[
                ("Dir_Net/A.txt", "a"),
                ("Dir_net/A.txt", "other"),
                ("Guide.txt", "g"),
                ("guide.txt", "other"),
            ];
            let mut wrong = Vec::new();
            for given in ["Dir_net", "Dir_net/A.txt", "guide.txt"] {
                let fixture = layout_repository(committed, on_disk).await;
                let (current, staged, _) =
                    state::State::deserialize_current_and_staged(fixture.repository.clone())
                        .await
                        .expect("Failed to deserialize the states");
                let staged = staged.unwrap_or_else(|| current.clone());
                let reported = test_reported(
                    &test_scan_path_with_intent(
                        fixture.repository.clone(),
                        staged,
                        current,
                        Some(relative_path(given)),
                        FilesystemDiffIntent::ReportTracked,
                    )
                    .await,
                );
                if !reported.is_empty() {
                    wrong.push(format!("{given}: {reported:?}"));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// A new file beside a nested working copy of the same folded name, which sorts last in byte
    /// order and so stands for the name: a status scan reports the file as added, once and again,
    /// rather than dropping it with the working copy the walk leaves out.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn scan_reports_a_new_file_beside_a_nested_working_copy_of_its_name() {
        use lore_revision::interface::LoreFileAction;
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let (repository, _dir) = status_layout_repository(
                &[("Keep.txt", "k")],
                &[
                    ("Keep.txt", "k"),
                    ("X.txt", "x"),
                    ("x.txt/.lore/marker", "m"),
                ],
            )
            .await;
            for _ in 0..2 {
                let reported = test_status_events_at(repository.clone(), None, true).await;
                assert!(
                    reported
                        .iter()
                        .any(|(path, action, _)| path == "X.txt" && *action == LoreFileAction::Add),
                    "{reported:?}"
                );
            }
        })
        .await;
    }

    /// A tracked file the ignore file excludes, unchanged, beside a second spelling of it holding
    /// other content, which the ignore file excludes too and the tree does not track: a scan that
    /// reports and one that marks report nothing, and the marking scan leaves the tracked file
    /// unmarked.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn scan_leaves_out_an_ignored_second_spelling_of_a_tracked_file() {
        use lore_revision::fs::filesystem_provider::FilesystemDiffIntent;
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            for intent in [
                FilesystemDiffIntent::Report,
                FilesystemDiffIntent::MarkDirty,
            ] {
                let (repository, _, tempdir) = ignoring_repository(&["Build.log"], "*.log\n").await;
                test_file_write(tempdir.join("build.log").as_path(), b"other");
                let (current, staged, _) =
                    state::State::deserialize_current_and_staged(repository.clone())
                        .await
                        .expect("Failed to deserialize the states");
                let staged = staged.unwrap_or_else(|| current.clone());
                let reported = test_reported(
                    &test_scan_with_intent(repository.clone(), staged.clone(), current, intent)
                        .await,
                );
                assert!(reported.is_empty(), "{intent:?}: {reported:?}");
                let tracked = staged
                    .find_node(repository.clone(), "Build.log")
                    .await
                    .expect("Failed to find the tracked file");
                assert!(!tracked.is_dirty(), "{intent:?}: {tracked:?}");
            }
        })
        .await;
    }

    /// What each walk that only reports finds in the instance, as action and path, each sorted:
    /// `lore diff` of the working tree, a walk that reports from the saved dirty marks, and a
    /// status scan run as a dry run.
    async fn reporting_walks(repository: &Arc<RepositoryContext>) -> Vec<Vec<(String, String)>> {
        use lore_revision::fs::filesystem_provider::FilesystemDiffIntent;
        let (current, staged, _) = state::State::deserialize_current_and_staged(repository.clone())
            .await
            .expect("Failed to deserialize the states");
        let staged = staged.unwrap_or_else(|| current.clone());
        let diffed = lore_revision::diff::diff_filesystem_paths(
            repository.clone(),
            current.clone(),
            staged.clone(),
            None,
        )
        .await
        .expect("Failed to diff the working tree");
        let reported = test_scan_with_intent(
            repository.clone(),
            staged,
            current,
            FilesystemDiffIntent::Report,
        )
        .await;
        let mut walks = vec![test_reported(&diffed), test_reported(&reported)];
        walks.push(
            test_status_events_with(repository.clone(), None, true, dry_run())
                .await
                .into_iter()
                .map(|(path, action, _)| (format!("{action:?}"), path))
                .collect(),
        );
        for walk in &mut walks {
            walk.sort();
        }
        walks
    }

    /// [`reporting_walks`] after a status scan of an instance of `committed` over `on_disk`, with
    /// `removed` then taken off the working tree.
    async fn reporting_walks_after_a_scan(
        committed: Layout<'_>,
        on_disk: Layout<'_>,
        removed: Option<&str>,
    ) -> Vec<Vec<(String, String)>> {
        let (repository, _dir) = status_layout_repository(committed, on_disk).await;
        test_status_events_at(repository.clone(), None, true).await;
        if let Some(removed) = removed {
            let root = repository.require_path().expect("a path").to_path_buf();
            std::fs::remove_file(root.join(removed)).expect("remove the file");
        }
        reporting_walks(&repository).await
    }

    /// A tracked directory `Dir_Net` on disk under its own spelling and as `Dir_net`, a status
    /// scan having saved below `Dir_Net` what `Dir_net` holds: a file, a directory holding one,
    /// and two files of which one is then removed. Each walk that only reports then reports what
    /// it reports where the working tree holds the same below `Dir_Net`, a file on disk at its
    /// path on disk: no file `Dir_net` holds is reported deleted, and the file removed is.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn reporting_walks_after_a_scan_of_two_spellings_report_what_one_spelling_does() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let committed: Layout<'_> = &[("Dir_Net/A.txt", "a")];
            let layouts: [(&str, Layout<'_>, Option<&str>); 3] = [
                ("file", &[("Dir_net/C.txt", "c")], None),
                ("nested directory", &[("Dir_net/Sub/C.txt", "c")], None),
                (
                    "gone",
                    &[("Dir_net/C.txt", "c"), ("Dir_net/D.txt", "d")],
                    Some("C.txt"),
                ),
            ];
            let mut wrong = Vec::new();
            for (label, other, removed) in layouts {
                let on_disk: Vec<(&str, &str)> = std::iter::once(("Dir_Net/A.txt", "a"))
                    .chain(other.iter().copied())
                    .collect();
                let tree_spelled: Vec<(String, &str)> = on_disk
                    .iter()
                    .map(|(path, content)| (path.replace("Dir_net", "Dir_Net"), *content))
                    .collect();
                let tree_spelled: Vec<(&str, &str)> = tree_spelled
                    .iter()
                    .map(|(path, content)| (path.as_str(), *content))
                    .collect();
                let reported = reporting_walks_after_a_scan(
                    committed,
                    &on_disk,
                    removed.map(|name| format!("Dir_net/{name}")).as_deref(),
                )
                .await;
                let mut expected = reporting_walks_after_a_scan(
                    committed,
                    &tree_spelled,
                    removed.map(|name| format!("Dir_Net/{name}")).as_deref(),
                )
                .await;
                for walk in &mut expected {
                    for (action, path) in walk.iter_mut() {
                        if action != "D" && action != "Delete" && path != "Dir_Net/A.txt" {
                            *path = path.replace("Dir_Net", "Dir_net");
                        }
                    }
                    walk.sort();
                }
                if reported != expected {
                    wrong.push(format!("{label}: {reported:?}, not {expected:?}"));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// The tree [`FOUND_AGAIN`] is found again over, `Dir_Net/A.txt` staged as deleted.
    const FOUND_AGAIN_COMMITTED: Layout<'static> =
        &[("Dir_Net/A.txt", "a"), ("Dir_Net/B.txt", "b")];

    /// A file staged as deleted, then held again by the working tree: under the tree's spelling
    /// with the same content and with other content, under another spelling of its directory
    /// alone, and under another spelling of its directory beside the tree's spelling. Each with
    /// the path the file is at on disk.
    const FOUND_AGAIN: [(&str, Layout<'static>, &str); 4] = [
        (
            "tree's spelling",
            &[("Dir_Net/A.txt", "a"), ("Dir_Net/B.txt", "b")],
            "Dir_Net/A.txt",
        ),
        (
            "tree's spelling changed",
            &[("Dir_Net/A.txt", "x"), ("Dir_Net/B.txt", "b")],
            "Dir_Net/A.txt",
        ),
        (
            "other spelling alone",
            &[("Dir_net/A.txt", "a"), ("Dir_net/B.txt", "b")],
            "Dir_net/A.txt",
        ),
        (
            "both spellings",
            &[("Dir_net/A.txt", "a"), ("Dir_Net/B.txt", "b")],
            "Dir_net/A.txt",
        ),
    ];

    /// An instance of [`FOUND_AGAIN_COMMITTED`] with the deletion of `Dir_Net/A.txt` staged, the
    /// working tree then replaced with `found`.
    async fn found_again_repository(found: Layout<'_>) -> (Arc<RepositoryContext>, TempDir) {
        let (repository, dir) =
            status_layout_repository(FOUND_AGAIN_COMMITTED, &[("Dir_Net/B.txt", "b")]).await;
        let root = repository.require_path().expect("a path").to_path_buf();
        stage_paths(&repository, &root, &["Dir_Net/A.txt"], true, false).await;
        clear_working_tree(&root);
        write_layout(&root, found);
        (repository, dir)
    }

    /// The node of `Dir_Net/A.txt` the staged tree holds staged as deleted, where it holds one.
    async fn staged_deletion(repository: &Arc<RepositoryContext>) -> Option<node::NodeID> {
        let (current, staged, _) = state::State::deserialize_current_and_staged(repository.clone())
            .await
            .expect("Failed to deserialize the states");
        let state = staged.unwrap_or(current);
        for directory in children_named(repository, &state, node::ROOT_NODE, "Dir_Net").await {
            for file in children_named(repository, &state, directory, "A.txt").await {
                let node = state
                    .node(repository.clone(), file)
                    .await
                    .expect("Failed to read a node");
                if node.is_staged_delete() {
                    return Some(file);
                }
            }
        }
        None
    }

    /// A file staged as deleted and found again, each layout of [`FOUND_AGAIN`] and one where
    /// both spellings of its directory hold it: after one status scan and after two, no directory
    /// of the saved tree holds two nodes of one folded name, the deletion is still staged, and the
    /// second scan reports what the first does. A scan that marks reports the node staged as
    /// deleted as added once, at the file's path on disk, the tree's spelling where both hold it.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn scans_of_a_file_found_again_after_its_deletion_was_staged_save_no_second_node() {
        use lore_revision::fs::filesystem_provider::FilesystemDiffIntent;
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let both: (&str, Layout<'_>, &str) = (
                "both spellings hold it",
                &[
                    ("Dir_Net/A.txt", "a"),
                    ("Dir_net/A.txt", "x"),
                    ("Dir_Net/B.txt", "b"),
                ],
                "Dir_Net/A.txt",
            );
            let mut wrong = Vec::new();
            for (label, found, at) in FOUND_AGAIN.into_iter().chain([both]) {
                let (repository, _dir) = found_again_repository(found).await;
                let mut first = None;
                for scan in 0..2 {
                    let mut reported = test_status_events_at(repository.clone(), None, true).await;
                    reported.sort_by(|lhs, rhs| lhs.0.cmp(&rhs.0));
                    let twins = saved_tree_twins(&repository).await;
                    if !twins.is_empty() {
                        wrong.push(format!("{label}, scan {scan}: {twins:?}"));
                    }
                    if staged_deletion(&repository).await.is_none() {
                        wrong.push(format!("{label}, scan {scan}: the deletion is not staged"));
                    }
                    match &first {
                        None => first = Some(reported),
                        Some(first) if *first != reported => {
                            wrong
                                .push(format!("{label}, scan {scan}: {reported:?}, not {first:?}"));
                        }
                        Some(_) => {}
                    }
                }
                let (repository, _dir) = found_again_repository(found).await;
                let (current, staged, _) =
                    state::State::deserialize_current_and_staged(repository.clone())
                        .await
                        .expect("Failed to deserialize the states");
                let staged = staged.unwrap_or_else(|| current.clone());
                let deleted = staged_deletion(&repository).await;
                let marked = test_scan_with_intent(
                    repository.clone(),
                    staged,
                    current,
                    FilesystemDiffIntent::MarkDirty,
                )
                .await;
                let paired: Vec<(String, String)> = test_reported(
                    &marked
                        .into_iter()
                        .filter(|change| Some(change.to.mapping.node) == deleted)
                        .collect::<Vec<_>>(),
                );
                if paired != [("A".to_string(), at.to_string())] {
                    wrong.push(format!("{label}, marking walk: {paired:?}"));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }

    /// [`found_again_repository`] of `found`, scanned by `scans` statuses, then staged at the
    /// root under `case_change` with `globals`, walking where `scan`.
    async fn stage_found_again(
        found: Layout<'_>,
        scans: usize,
        scan: bool,
        case_change: stage::StageCaseChange,
        globals: LoreGlobalArgs,
    ) -> CaseStage {
        let (repository, _dir) = found_again_repository(found).await;
        for _ in 0..scans {
            test_status_events_at(repository.clone(), None, true).await;
        }
        let root = repository.require_path().expect("a path").to_path_buf();
        let before = held_below(&root);
        let staged = LORE_CONTEXT
            .scope(
                test_execution_with(globals),
                file::stage::stage(
                    repository.clone(),
                    repository.try_write_token().expect("writable"),
                    LoreArray::from_vec(vec![LoreString::from(&root)]),
                    StageOptions {
                        case_change,
                        scan,
                        ..Default::default()
                    },
                ),
            )
            .await;
        let tree = match &staged {
            Ok(signature) => staged_layout(&repository, *signature).await,
            Err(_) => Vec::new(),
        };
        CaseStage {
            staged: staged.is_ok(),
            error: staged.err(),
            tree,
            next: next_layout(&repository).await,
            before,
            after: held_below(&root),
        }
    }

    /// A file staged as deleted and found again, each layout of [`FOUND_AGAIN`]: a stage of the
    /// root from the dirty marks after one status scan or two, under each case option, real and
    /// dry run, stages what `lore stage --scan` of the root stages in a fresh instance, fails
    /// where it fails, and leaves the working tree as it does; a dry run changes nothing on disk.
    #[tokio::test]
    #[allow(clippy::large_futures)]
    async fn stage_after_a_scan_of_a_file_found_again_stages_what_a_walk_stages() {
        if !spellings_coexist() {
            return;
        }
        in_execution(async {
            let mut wrong = Vec::new();
            for (label, found, _) in FOUND_AGAIN {
                for case_change in CASE_OPTIONS {
                    let walked = stage_found_again(found, 0, true, case_change, plain()).await;
                    for scans in [1, 2] {
                        for globals in [plain(), dry_run()] {
                            let marked = stage_found_again(
                                found,
                                scans,
                                false,
                                case_change,
                                globals.clone(),
                            )
                            .await;
                            let on_disk_right = if globals.dry_run == 0 {
                                files_on_disk(&marked) == files_on_disk(&walked)
                            } else {
                                marked.before == marked.after
                            };
                            if (marked.staged, &marked.tree) != (walked.staged, &walked.tree)
                                || !on_disk_right
                            {
                                wrong.push(format!(
                                    "{label}, {case_change:?}, {scans} scans, dry run {}: {:?} \
                                     {:?} on disk {:?}, walked {:?} {:?} on disk {:?}",
                                    globals.dry_run,
                                    marked.staged,
                                    marked.tree,
                                    files_on_disk(&marked),
                                    walked.staged,
                                    walked.tree,
                                    files_on_disk(&walked)
                                ));
                            }
                        }
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        })
        .await;
    }
}
