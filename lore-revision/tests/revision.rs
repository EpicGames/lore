// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use lore_base::runtime::LORE_CONTEXT;
    use lore_base::types::Address;
    use lore_revision::change;
    use lore_revision::change::NodeChange;
    use lore_revision::change::NodeChangeState;
    use lore_revision::lore::RepositoryId;
    use lore_revision::node::NodeFlags;
    use lore_revision::repository::RepositoryContext;
    use lore_revision::revision;
    use lore_revision::revision::ResolveSearchLocation;
    use lore_revision::revision::diff::LoreRevisionDiffFileEventData;
    use lore_revision::state::NodeMapping;
    use lore_revision::state::State;
    use lore_revision::util::path::RelativePathBuf;

    include!("helper.rs");

    async fn make_repo_context() -> Arc<RepositoryContext> {
        let (immutable, mutable, _execution) =
            test_store_create().await.expect("Failed to create stores");
        let tempdir = generate_tempdir();
        Arc::new(RepositoryContext::new(
            default_repository_creation_args(immutable, mutable).with_path(tempdir.path()),
        ))
    }

    // Exercises the BranchError::NotExist arm of branch::resolve.
    #[tokio::test]
    async fn resolve_unresolvable_branch_specifier_returns_revision_not_found() {
        let execution = setup_test_execution();
        LORE_CONTEXT
            .scope(execution, async move {
                let repository = make_repo_context().await;
                let err = revision::resolve_boxed(
                    repository,
                    "no-such-branch@5",
                    ResolveSearchLocation::Local,
                )
                .await
                .expect_err("resolve should fail for unknown branch");
                assert!(
                    err.is_revision_not_found(),
                    "expected RevisionNotFound, got {err:?}"
                );
                assert!(!err.is_internal());
            })
            .await;
    }

    // Exercises the path where branch::resolve succeeds with a default
    // BranchStatus but the find lookups all miss — leaves `revision` zero.
    #[tokio::test]
    async fn resolve_unknown_revision_number_on_unknown_uuid_returns_revision_not_found() {
        let execution = setup_test_execution();
        LORE_CONTEXT
            .scope(execution, async move {
                let repository = make_repo_context().await;
                let signature = format!("{}@5", uuid::Uuid::now_v7());
                let err =
                    revision::resolve_boxed(repository, signature, ResolveSearchLocation::Local)
                        .await
                        .expect_err("resolve should fail for unknown revision number");
                assert!(
                    err.is_revision_not_found(),
                    "expected RevisionNotFound, got {err:?}"
                );
                assert!(!err.is_internal());
            })
            .await;
    }

    // Malformed user input is a user-actionable error: surface RevisionNotFound so
    // the CLI can tell the user their signature is unknown rather than burying it
    // as Internal.
    #[tokio::test]
    async fn resolve_malformed_bare_signature_returns_revision_not_found() {
        let execution = setup_test_execution();
        LORE_CONTEXT
            .scope(execution, async move {
                let repository = make_repo_context().await;
                let err = revision::resolve_boxed(
                    repository,
                    "not-a-hash-and-no-at",
                    ResolveSearchLocation::Local,
                )
                .await
                .expect_err("resolve should fail for malformed signature");
                assert!(
                    err.is_revision_not_found(),
                    "expected RevisionNotFound, got {err:?}"
                );
                assert!(!err.is_internal());
            })
            .await;
    }

    // A partial hash signature is a form that is not supported rather than a
    // revision that could not be found: reporting it as missing would send the
    // user looking for a revision they never named.
    #[tokio::test]
    async fn resolve_partial_hash_signature_is_not_supported() {
        let execution = setup_test_execution();
        LORE_CONTEXT
            .scope(execution, async move {
                let repository = make_repo_context().await;
                let err =
                    revision::resolve_boxed(repository, "abc123", ResolveSearchLocation::Local)
                        .await
                        .expect_err("resolve should refuse a partial hash signature");
                assert!(err.is_not_supported(), "expected NotSupported, got {err:?}");
                assert!(!err.is_internal());
            })
            .await;
    }

    // The same refusal after the `@`, where a branch is named but the signature
    // is still only part of one.
    #[tokio::test]
    async fn resolve_partial_hash_signature_on_a_branch_is_not_supported() {
        let execution = setup_test_execution();
        LORE_CONTEXT
            .scope(execution, async move {
                let repository = make_repo_context().await;
                let signature = format!("{}@abc123", uuid::Uuid::now_v7());
                let err =
                    revision::resolve_boxed(repository, signature, ResolveSearchLocation::Local)
                        .await
                        .expect_err("resolve should refuse a partial hash signature");
                assert!(err.is_not_supported(), "expected NotSupported, got {err:?}");
                assert!(!err.is_internal());
            })
            .await;
    }

    // Digits are a revision number at every length but one: at the full hash
    // length they are a signature, which resolves to itself without a lookup.
    #[tokio::test]
    async fn resolve_reads_hash_length_digits_as_a_signature() {
        let execution = setup_test_execution();
        LORE_CONTEXT
            .scope(execution, async move {
                let repository = make_repo_context().await;
                let signature = "1".repeat(lore_base::types::HASH_STRING_LENGTH);
                let revision =
                    revision::resolve_boxed(repository, &signature, ResolveSearchLocation::Local)
                        .await
                        .expect("a whole signature resolves to itself");
                assert_eq!(revision.to_string(), signature);
            })
            .await;
    }

    // Revision numbering starts at one, so zero names no revision. Refused
    // before any lookup rather than after walking the whole history.
    #[tokio::test]
    async fn resolve_revision_number_zero_returns_revision_not_found() {
        let execution = setup_test_execution();
        LORE_CONTEXT
            .scope(execution, async move {
                let repository = make_repo_context().await;
                let signature = format!("{}@0", uuid::Uuid::now_v7());
                let err =
                    revision::resolve_boxed(repository, signature, ResolveSearchLocation::Local)
                        .await
                        .expect_err("resolve should fail for revision number zero");
                assert!(
                    err.is_revision_not_found(),
                    "expected RevisionNotFound, got {err:?}"
                );
                assert!(!err.is_internal());
            })
            .await;
    }

    // Exercises the branch@LATEST arm: with a latest on neither side the miss
    // surfaces as RevisionNotFound. The fixture carries no remote, so this says
    // nothing about search-location handling — see
    // scripts/test/test_local_reads_skip_connect.py for that.
    #[tokio::test]
    async fn resolve_latest_local_only_returns_revision_not_found_without_remote() {
        let execution = setup_test_execution();
        LORE_CONTEXT
            .scope(execution, async move {
                let repository = make_repo_context().await;
                let signature = format!("{}@LATEST", uuid::Uuid::now_v7());
                let err =
                    revision::resolve_boxed(repository, signature, ResolveSearchLocation::Local)
                        .await
                        .expect_err("resolve should fail for unknown branch latest");
                assert!(
                    err.is_revision_not_found(),
                    "expected RevisionNotFound, got {err:?}"
                );
                assert!(!err.is_internal());
            })
            .await;
    }

    // The latest names a state that is never stored: the search stops before it reads one.
    #[allow(clippy::disallowed_methods)]
    #[tokio::test]
    async fn a_cancelled_resolve_by_number_returns_cancelled() {
        let execution = setup_test_execution();
        LORE_CONTEXT
            .scope(execution, async move {
                let (immutable, mutable, _execution) =
                    test_store_create().await.expect("Failed to create stores");
                let tempdir = generate_tempdir();
                let write_token =
                    lore_revision::repository::RepositoryWriteToken::acquire(tempdir.path()).await;
                let repository = Arc::new(
                    RepositoryContext::new(
                        default_repository_creation_args(immutable, mutable)
                            .with_path(tempdir.path()),
                    )
                    .with_write_token(write_token.share()),
                );
                let branch = lore_base::types::BranchId::from(uuid::Uuid::now_v7());
                lore_revision::branch::store_latest(
                    repository.clone(),
                    branch,
                    lore_base::types::Hash::default(),
                    lore_base::types::Hash::from([1; 32]),
                    lore_revision::branch::BranchLatestStatus::Divergent,
                )
                .await
                .expect("Seeding the latest must succeed");

                let cancellation = lore_revision::runtime::Cancellation::new();
                cancellation.cancel();
                let cancelled = Arc::new(
                    lore_revision::interface::ExecutionContext::new_client(
                        lore_revision::interface::LoreGlobalArgs::default(),
                        lore_revision::relay::EventDispatcher::no_dispatch(),
                    )
                    .with_cancellation(cancellation),
                );
                let err = LORE_CONTEXT
                    .scope(
                        cancelled,
                        revision::resolve_boxed(
                            repository,
                            format!("{branch}@1"),
                            ResolveSearchLocation::Local,
                        ),
                    )
                    .await
                    .expect_err("a cancelled resolve finds no revision");
                assert!(err.is_cancelled(), "{err:?}");
            })
            .await;
    }

    #[tokio::test]
    async fn test_diff3() {
        let (_immutable_store, _mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        LORE_CONTEXT
            .scope(execution.clone(), async move {
                let _repository = RepositoryId::default();

                // TODO(mjansson): Move more revision state and tree logic to Rust to be able to setup
                // the data and logic for these tests
                let _base = State::new();
                //let base_tree = base.deserialize_tree().await?;
                // ... setup base revision state

                let _source = State::new();
                //let source_tree = source.deserialize_tree().await?;
                // ... setup source revision state

                let _target = State::new();
                //let target_tree = target.deserialize_tree().await?;
                // ... setup target revision state

                /*
                    let _diff = diff3(
                        store,
                        repository,
                        None,
                        base.revision(),
                        source.revision(),
                        target.revision(),
                        false,
                    )
                    .await
                    .expect("Diff failed");
                */
            })
            .await;
    }

    fn diff_change(
        repository: &Arc<RepositoryContext>,
        state: &Arc<State>,
        action: change::FileAction,
        path: &str,
        from_path: Option<&str>,
    ) -> NodeChange {
        let side = |node, side_path: &str| NodeChangeState {
            mapping: NodeMapping {
                repository: repository.clone(),
                state: state.clone(),
                path: RelativePathBuf::new().push_and_freeze(side_path),
                node,
            },
            observed: None,
            mode: 0,
            flags: NodeFlags::NoFlags,
            address: Address::default(),
        };
        NodeChange {
            action,
            flags: change::Flags::None,
            from: side(1, from_path.unwrap_or_default()),
            to: side(2, path),
        }
    }

    // Without the source path the receiver sees a move as an add at the new path
    // and cannot reproduce it, so the event has to carry it across.
    #[tokio::test]
    async fn diff_file_event_carries_move_from_path() {
        let execution = setup_test_execution();
        LORE_CONTEXT
            .scope(execution, async move {
                let repository = make_repo_context().await;
                let state = State::new();
                let change = diff_change(
                    &repository,
                    &state,
                    change::FileAction::Move,
                    "new.txt",
                    Some("old.txt"),
                );

                let data = LoreRevisionDiffFileEventData::from_node_change(&change, true, true);

                assert_eq!(data.path.as_str(), "new.txt");
                assert_eq!(data.from_path.as_str(), "old.txt");
            })
            .await;
    }

    // A change with no source path maps to the empty string the C API documents,
    // not to a dangling pointer a receiver would read past.
    #[tokio::test]
    async fn diff_file_event_from_path_empty_without_move() {
        let execution = setup_test_execution();
        LORE_CONTEXT
            .scope(execution, async move {
                let repository = make_repo_context().await;
                let state = State::new();
                let change = diff_change(
                    &repository,
                    &state,
                    change::FileAction::Add,
                    "new.txt",
                    None,
                );

                let data = LoreRevisionDiffFileEventData::from_node_change(&change, false, true);

                assert!(data.from_path.is_empty());
                assert_eq!(data.from_path.as_str(), "");
            })
            .await;
    }

    #[test]
    fn from_metadata_with_truncated_utf8_value() {
        use lore_revision::metadata::Metadata;
        use lore_revision::metadata::MetadataType;
        use lore_revision::revision::RevisionMetadata;

        let mut metadata = Metadata::new();
        // Truncated UTF-8: \xe4\xb8 is a 3-byte sequence missing the final byte,
        // stored under the type that says it is text.
        metadata
            .set_typed("message", b"\xe4\xb8", MetadataType::String)
            .expect("set message");
        metadata
            .set_typed("created-by", b"\xe4\xb8", MetadataType::String)
            .expect("set created-by");

        let rev = RevisionMetadata::from_metadata(metadata);

        // message falls back to "<binary>" for invalid UTF-8
        assert_eq!(rev.message, "<binary>");
        // created_by falls back to None for invalid UTF-8
        assert!(rev.created_by.is_none());
    }

    /// The same bytes under the type that says they are not text are not read at
    /// all: an entry is read for what it says it is, and binary is not a message.
    #[test]
    fn from_metadata_ignores_a_text_key_stored_as_binary() {
        use lore_revision::metadata::Metadata;
        use lore_revision::revision::RevisionMetadata;

        let mut metadata = Metadata::new();
        metadata
            .set_binary("message", b"\xe4\xb8")
            .expect("set_binary message");
        metadata
            .set_binary("created-by", b"\xe4\xb8")
            .expect("set_binary created-by");

        let rev = RevisionMetadata::from_metadata(metadata);

        assert_eq!(rev.message, "");
        assert!(rev.created_by.is_none());
    }

    #[test]
    fn from_metadata_reads_every_origin_revision() {
        use lore_base::types::Hash;
        use lore_revision::metadata;
        use lore_revision::metadata::Metadata;
        use lore_revision::revision::RevisionMetadata;

        let cherry_picked = Hash::from([1; 32]);
        let reverted = Hash::from([2; 32]);

        let mut metadata = Metadata::new();
        metadata
            .set_hash(metadata::CHERRY_PICKED_FROM, cherry_picked)
            .expect("set cherry-picked-from");
        metadata
            .set_hash(metadata::REVERTED_FROM, reverted)
            .expect("set reverted-from");

        let rev = RevisionMetadata::from_metadata(metadata);

        assert_eq!(rev.cherry_picked_from, Some(cherry_picked));
        assert_eq!(rev.reverted_from, Some(reverted));
    }
}
