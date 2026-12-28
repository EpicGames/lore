// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Commits and pushes against an in-process `lore://` server whose immutable store drops the
//! writes of chosen fragments, refuses the first write of one, or returns `SlowDown` for every
//! copy. The client runs through the `lore` entry points the CLI calls.
//!
//! The two tests of a copy the server keeps throttling run in a process of their own
//! (`lore_base::own_process!`), which lowers the process-wide store back-off ladder to one wait, so
//! they reach the end of the client's ladder in seconds; the other tests keep the default ladder.

#[cfg(all(test, feature = "integration_tests"))]
mod server_store_faults_tests {
    use std::collections::HashSet;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use lore::branch::LoreBranchCreateArgs;
    use lore::branch::LoreBranchMergeIntoArgs;
    use lore::branch::LoreBranchPushArgs;
    use lore::file::LoreFileResetToLastMergedArgs;
    use lore::file::LoreFileStageArgs;
    use lore::repository::LoreRepositoryCloneArgs;
    use lore::repository::LoreRepositoryCreateArgs;
    use lore::repository::LoreRepositoryGcArgs;
    use lore::repository::LoreRepositoryStatusArgs;
    use lore::revision::LoreRevisionCommitArgs;
    use lore_base::error::AddressNotFound;
    use lore_base::error::LoreErrorCode;
    use lore_base::error::SlowDown;
    use lore_base::runtime::LORE_CONTEXT;
    use lore_base::test_util::TempDir;
    use lore_base::types::Address;
    use lore_base::types::Hash;
    use lore_base::types::Partition;
    use lore_revision::branch::push::PushError;
    use lore_revision::event::LoreEvent;
    use lore_revision::interface::ExecutionContext;
    use lore_revision::interface::LoreArray;
    use lore_revision::interface::LoreGlobalArgs;
    use lore_revision::interface::LoreString;
    use lore_revision::relay::EventDispatcher;
    use lore_revision::repository::CONFIG;
    use lore_revision::repository::DOT_LORE;
    use lore_revision::repository::LoreSharedStoreMode;
    use lore_revision::repository::RepositoryAccess;
    use lore_revision::repository::RepositoryConfig;
    use lore_revision::repository::RepositoryWriteToken;
    use lore_revision::repository::load_and_connect_with_token;
    use lore_storage::ImmutableStore;
    use lore_storage::StoreMatch;
    use lore_storage::immutable_store::StoreError;
    use lore_storage::immutable_store::query_one;
    use lore_storage::test_util::HookedImmutableStore;
    use lore_storage::test_util::ImmutableCall;
    use lore_storage::test_util::retry_store_calls_once;
    use rand::Rng;

    use crate::common::net_common::InterceptStore;
    use crate::common::net_common::Intercepted;
    use crate::common::net_common::Partitions;
    use crate::common::net_common::PutFault;
    use crate::common::net_common::TestServerStop;
    use crate::common::net_common::events_of;
    use crate::common::net_common::make_backends;
    use crate::common::net_common::start_lore_server;
    use crate::common::net_common::status_and_events_of;

    /// The fragments of the files [`a_push_fails_when_the_server_drops_the_writes_of_its_fragments`]
    /// commits whose writes the server drops: the one fragment of 64 KiB of zeros, and one of the
    /// fragments of 1 MiB of `0xaa`. Tied to those bytes; change them together.
    const DROPPED_FRAGMENT_HASHES: [&str; 2] = [
        "9d3f226e7cb165563394906ba32e9fc3a6d0f9721287a9485d1e0533112bdd01",
        "df80769bd5cdcb27d9073fb6cca35737e0a0d7d4d6306971923efff5b77b717f",
    ];

    /// The fragment of [`distinct_content`] with the highest hash. A push uploads in hash order,
    /// so the fragment list and every other fragment go up before the refused one fails the push. Tied
    /// to the bytes [`distinct_content`] writes; change them together.
    const REFUSED_FRAGMENT_HASH: &str =
        "ec2de87711a81bb44a1a7d72685e494c39e9f66c61105e2e51a80789c4de8452";

    /// The fragment list of [`distinct_content`]. Tied to its bytes like [`REFUSED_FRAGMENT_HASH`].
    const LIST_HASH: &str = "c6f1ceb7e5c944cd34fbdc730ada1aba10fe1fb6752d81219ce57f184c66065e";

    /// The size of the content the copy slow-down tests commit: large enough to tell its transfer
    /// apart from the revision tree's own blocks. Random, so compression can't shrink it into that
    /// range.
    const BLOB_SIZE: usize = 1024 * 1024;

    fn hash(hex: &str) -> Hash {
        hex.parse().expect("a hash in hex")
    }

    /// A `lore://` server over in-memory stores, its immutable store wrapped.
    struct FaultServer {
        url: String,
        /// The store the wrapper wraps, which holds what the server actually stored.
        inner: Arc<dyn ImmutableStore>,
        _stop: TestServerStop,
    }

    /// Starts a [`FaultServer`] whose immutable store, which isolates partitions as Lore Server's
    /// does, is wrapped as `wrap` wraps it.
    async fn start_server(
        wrap: impl FnOnce(Arc<dyn ImmutableStore>) -> Arc<dyn ImmutableStore>,
    ) -> FaultServer {
        LORE_CONTEXT
            .scope(crate::setup_execution("store-faults".to_string()), async {
                let (inner, mutable) = make_backends(Partitions::Isolated).await;
                let (url, stop) = start_lore_server(wrap(inner.clone()), mutable);
                FaultServer {
                    url,
                    inner,
                    _stop: stop,
                }
            })
            .await
    }

    impl FaultServer {
        /// Whether the server holds content with `hash` in `repository`, under any context.
        async fn holds(&self, repository: Partition, hash: Hash) -> bool {
            let address = Address {
                hash,
                context: Default::default(),
            };
            LORE_CONTEXT
                .scope(crate::setup_execution("store-faults".to_string()), async {
                    query_one(&self.inner, repository, address)
                        .await
                        .expect("the server's store returns the query's result")
                        .match_made
                        >= StoreMatch::MatchPartition
                })
                .await
        }
    }

    /// The global arguments of a call on the instance at `dir`.
    fn globals(dir: &Path) -> LoreGlobalArgs {
        LoreGlobalArgs {
            repository_path: dir.into(),
            identity: "test-user".into(),
            ..Default::default()
        }
    }

    /// [`globals`] for a call that doesn't reach the server.
    fn offline(dir: &Path) -> LoreGlobalArgs {
        LoreGlobalArgs {
            offline: 1,
            ..globals(dir)
        }
    }

    fn write_file(dir: &Path, name: &str, content: &[u8]) {
        std::fs::write(dir.join(name), content).expect("the test writes the file");
    }

    fn paths(dir: &Path, names: &[&str]) -> LoreArray<LoreString> {
        LoreArray::from_vec(
            names
                .iter()
                .map(|name| LoreString::from(&dir.join(name)))
                .collect(),
        )
    }

    /// Creates a repository with `id` on `server`, its instance at `dir` with a store of its own.
    async fn create(server: &FaultServer, dir: &Path, id: Partition) {
        events_of("creating the repository", |callback| {
            lore::repository::create(
                globals(dir),
                LoreRepositoryCreateArgs {
                    repository_url: format!("{}/{id}", server.url).as_str().into(),
                    description: LoreString::default(),
                    id: id.to_string().as_str().into(),
                    use_shared_store: LoreSharedStoreMode::Disabled,
                    shared_store_path: LoreString::default(),
                    vfs: Default::default(),
                },
                callback,
            )
        })
        .await;
    }

    /// Clones `repository` from `server` into `dir`, with a store of its own.
    async fn clone(server: &FaultServer, repository: Partition, dir: &Path) {
        events_of("cloning the repository", |callback| {
            lore::repository::clone(
                globals(dir),
                LoreRepositoryCloneArgs {
                    repository_url: format!("{}/{repository}", server.url).as_str().into(),
                    use_shared_store: LoreSharedStoreMode::Disabled,
                    ..Default::default()
                },
                callback,
            )
        })
        .await;
    }

    /// Stages every change under `dir`, scanning for them.
    async fn stage_all(dir: &Path) {
        events_of("staging", |callback| {
            lore::file::stage(
                offline(dir),
                LoreFileStageArgs {
                    paths: paths(dir, &["."]),
                    case_change: 0,
                    scan: 1,
                },
                callback,
            )
        })
        .await;
    }

    /// Stages the change to `name` in `dir`.
    async fn stage(dir: &Path, name: &str) {
        events_of("staging", |callback| {
            lore::file::stage(
                offline(dir),
                LoreFileStageArgs {
                    paths: paths(dir, &[name]),
                    case_change: 0,
                    scan: 0,
                },
                callback,
            )
        })
        .await;
    }

    /// Commits what is staged, with `globals`, and returns the commit's events.
    async fn commit(globals: LoreGlobalArgs, message: &str) -> Vec<LoreEvent> {
        events_of("committing", |callback| {
            lore::revision::commit(
                globals,
                LoreRevisionCommitArgs {
                    message: message.into(),
                    ..Default::default()
                },
                callback,
            )
        })
        .await
    }

    /// Pushes the current branch of the instance at `dir`, and returns its status and events.
    async fn push(dir: &Path) -> (i32, Vec<LoreEvent>) {
        status_and_events_of(|callback| {
            lore::branch::push(
                globals(dir),
                LoreBranchPushArgs {
                    branch: LoreString::default(),
                    fast_forward_merge: 0,
                },
                callback,
            )
        })
        .await
    }

    /// Pushes the current branch of the instance at `dir`, and panics unless the push succeeds.
    async fn push_events_of(dir: &Path) -> Vec<LoreEvent> {
        let (status, events) = push(dir).await;
        assert_eq!(status, 0, "the push must succeed");
        events
    }

    /// The error of a push of the current branch of the instance at `dir`, made through the
    /// library call that `lore::branch::push` runs, which keeps the error's fields.
    async fn push_error(dir: &Path) -> PushError {
        let context = Arc::new(ExecutionContext::new_client(
            globals(dir),
            EventDispatcher::no_dispatch(),
        ));
        LORE_CONTEXT
            .scope(context, async {
                let token = RepositoryWriteToken::acquire(dir).await;
                let repository = load_and_connect_with_token(
                    dir,
                    RepositoryAccess::ReadWrite,
                    Some(token.share()),
                )
                .await
                .expect("the instance opens");
                lore::branch::push_impl(
                    repository,
                    &token,
                    LoreBranchPushArgs {
                        branch: LoreString::default(),
                        fast_forward_merge: 0,
                    },
                )
                .await
                .expect_err("the push must fail")
            })
            .await
    }

    /// Whether the local store of the instance at `dir` holds content with `hash` in
    /// `repository`, under any context.
    async fn local_store_holds(dir: &Path, repository: Partition, hash: Hash) -> bool {
        let context = Arc::new(ExecutionContext::new_client(
            offline(dir),
            EventDispatcher::no_dispatch(),
        ));
        LORE_CONTEXT
            .scope(context, async {
                let store = load_and_connect_with_token(dir, RepositoryAccess::ReadOnly, None)
                    .await
                    .expect("the instance opens")
                    .immutable_store();
                let address = Address {
                    hash,
                    context: Default::default(),
                };
                query_one(&store, repository, address)
                    .await
                    .expect("the local store returns the query's result")
                    .match_made
                    >= StoreMatch::MatchPartition
            })
            .await
    }

    /// Sets the caps the local store of the instance at `dir` collects to.
    async fn set_store_caps(dir: &Path, max_size: usize, max_capacity: usize) {
        let path = dir.join(DOT_LORE).join(CONFIG);
        let mut config: RepositoryConfig = lore_revision::util::config::load(&path)
            .await
            .expect("the instance config loads");
        let store = config.store.get_or_insert_default();
        store.max_size = Some(max_size);
        store.max_capacity = Some(max_capacity);
        lore_revision::util::config::save(&config, &path)
            .await
            .expect("the instance config saves");
    }

    /// 1 MiB of bytes that split into fragments of distinct content.
    fn distinct_content() -> Vec<u8> {
        const DIGESTS: u32 = 32768;
        let mut content = Vec::with_capacity(DIGESTS as usize * ring::digest::SHA256_OUTPUT_LEN);
        for index in 0..DIGESTS {
            content.extend_from_slice(
                ring::digest::digest(&ring::digest::SHA256, &index.to_le_bytes()).as_ref(),
            );
        }
        content
    }

    /// The last event of `events` that `pick` picks.
    fn last_of<T>(events: &[LoreEvent], pick: impl Fn(&LoreEvent) -> Option<T>) -> Option<T> {
        events.iter().rev().find_map(pick)
    }

    /// The fragments whose writes [`start_dropping_server`]'s server drops.
    fn dropped_fragments() -> HashSet<Hash> {
        DROPPED_FRAGMENT_HASHES
            .iter()
            .map(|hex| hash(hex))
            .collect()
    }

    /// Starts a [`FaultServer`] that drops the writes of [`dropped_fragments`]: it reports each
    /// as stored and stores none.
    async fn start_dropping_server() -> FaultServer {
        start_server(|inner| {
            InterceptStore::intercepting_puts(
                inner,
                Intercepted::Hashes(dropped_fragments()),
                PutFault::Discard,
                Duration::ZERO,
            )
        })
        .await
    }

    /// The name of the text file the tests of the dropping server commit.
    const TEXT_FILE: &str = "text-File.txt";

    /// The content of [`TEXT_FILE`], which holds no dropped fragment.
    const TEXT: &[u8] = b"One line\nAnother line\nThird line\n";

    /// Commits files holding [`dropped_fragments`] in a new repository on `server`, at an
    /// instance it returns, and pushes them, which fails with `AddressNotFound`.
    async fn fail_a_push_of_dropped_fragments(server: &FaultServer) -> TempDir {
        let dir = TempDir::new("store-faults-dropped-");
        create(server, dir.path(), Partition::from(uuid::Uuid::now_v7())).await;
        write_file(dir.path(), TEXT_FILE, TEXT);
        write_file(dir.path(), "some_other.uasset", &vec![0u8; 64 * 1024]);
        write_file(
            dir.path(),
            "some_large_file.uasset",
            &vec![0xaau8; 1024 * 1024],
        );
        stage_all(dir.path()).await;
        commit(globals(dir.path()), "Files the server drops fragments of").await;
        let (status, _) = push(dir.path()).await;
        assert_eq!(status, AddressNotFound::FFI_CODE);
        dir
    }

    /// A push of files holding fragments whose writes the server drops fails with
    /// `AddressNotFound`, naming one of the dropped fragments.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_push_fails_when_the_server_drops_the_writes_of_its_fragments() {
        let dropped = dropped_fragments();
        let server = start_dropping_server().await;
        let dir = fail_a_push_of_dropped_fragments(&server).await;
        match push_error(dir.path()).await {
            PushError::AddressNotFound(missing) => {
                let address = Address::from(&missing.address[..]);
                assert!(
                    dropped.contains(&address.hash),
                    "the push names {address}, not a dropped fragment"
                );
            }
            error => panic!("the push must fail for a missing fragment, failed with {error:?}"),
        }
    }

    /// On a server that drops the writes of [`dropped_fragments`], after a push of them failed,
    /// another repository's content, which holds none of them, goes through: the repository
    /// commits and pushes, and an instance cloned from it deletes a file on a branch, resets it
    /// to the last revision merged from `main`, which reintroduces it in another context, pushes
    /// the branch and merges it into `main`, and every step succeeds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn operations_of_another_repository_succeed_after_a_push_fails_on_dropped_writes() {
        let server = start_dropping_server().await;
        fail_a_push_of_dropped_fragments(&server).await;
        let source = TempDir::new("store-faults-source-");
        let repository = Partition::from(uuid::Uuid::now_v7());
        create(&server, source.path(), repository).await;
        write_file(source.path(), TEXT_FILE, TEXT);
        stage_all(source.path()).await;
        commit(globals(source.path()), "Add the text file").await;
        push_events_of(source.path()).await;

        let cloned = TempDir::new("store-faults-cloned-");
        clone(&server, repository, cloned.path()).await;
        events_of("creating the branch", |callback| {
            lore::branch::create(
                globals(cloned.path()),
                LoreBranchCreateArgs {
                    branch: "test-branch".into(),
                    category: LoreString::default(),
                    id: LoreString::default(),
                    scope: LoreString::default(),
                },
                callback,
            )
        })
        .await;
        std::fs::remove_file(cloned.path().join(TEXT_FILE)).expect("the test deletes the file");
        stage(cloned.path(), TEXT_FILE).await;
        commit(globals(cloned.path()), "Delete the text file").await;
        events_of(
            "resetting the file to the last merge from main",
            |callback| {
                lore::file::reset_to_last_merged(
                    globals(cloned.path()),
                    LoreFileResetToLastMergedArgs {
                        paths: paths(cloned.path(), &[TEXT_FILE]),
                        branch: "main".into(),
                        purge: 0,
                        merge_side: 0,
                    },
                    callback,
                )
            },
        )
        .await;
        stage(cloned.path(), TEXT_FILE).await;
        commit(globals(cloned.path()), "Restore the text file").await;
        push_events_of(cloned.path()).await;
        events_of("merging the branch into main", |callback| {
            lore::branch::merge_into(
                globals(cloned.path()),
                LoreBranchMergeIntoArgs {
                    branch: "main".into(),
                    branch_id: Default::default(),
                    message: "CHECK IN CHANGES".into(),
                    link: LoreString::default(),
                    ignore_links: 0,
                    inherit_metadata: Default::default(),
                    metadata_keys: Default::default(),
                    metadata_values: Default::default(),
                    metadata_formats: Default::default(),
                },
                callback,
            )
        })
        .await;
    }

    /// A push that fails part way, on the server refusing the first write of one fragment, leaves the
    /// server holding the fragment list but not that fragment. Once garbage collection evicts the
    /// list from the local store, the next push still uploads the fragment: the instance is in sync
    /// with the remote, and an instance cloned from the server reads the file back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_push_after_a_failed_push_uploads_what_an_evicted_list_names() {
        let refused = hash(REFUSED_FRAGMENT_HASH);
        let list = hash(LIST_HASH);
        let server = start_server(|inner| {
            InterceptStore::intercepting_puts(
                inner,
                Intercepted::Hashes(HashSet::from([refused])),
                PutFault::RefuseFirst(1),
                Duration::ZERO,
            )
        })
        .await;
        let dir = TempDir::new("store-faults-refused-");
        let repository = Partition::from(uuid::Uuid::now_v7());
        create(&server, dir.path(), repository).await;
        let content = distinct_content();
        write_file(dir.path(), "large.uasset", &content);
        stage_all(dir.path()).await;
        commit(
            LoreGlobalArgs {
                local: 1,
                ..globals(dir.path())
            },
            "Large file",
        )
        .await;

        let (status, _) = push(dir.path()).await;
        assert_eq!(
            status,
            LoreErrorCode::Internal as i32,
            "the push fails on the refused write"
        );
        assert!(
            server.holds(repository, list).await,
            "the fragment list went up"
        );
        assert!(
            !server.holds(repository, refused).await,
            "the refused fragment did not"
        );

        assert!(local_store_holds(dir.path(), repository, list).await);
        set_store_caps(dir.path(), 1, 1).await;
        events_of("collecting the local store", |callback| {
            lore::repository::gc(globals(dir.path()), LoreRepositoryGcArgs {}, callback)
        })
        .await;
        assert!(
            !local_store_holds(dir.path(), repository, list).await,
            "garbage collection evicted the list"
        );
        push_events_of(dir.path()).await;

        assert!(server.holds(repository, refused).await);
        let status = events_of("reading the status", |callback| {
            lore::repository::status(
                globals(dir.path()),
                LoreRepositoryStatusArgs {
                    staged: 0,
                    scan: 0,
                    check_dirty: 0,
                    reset: 0,
                    sync_point: 0,
                    revision_only: 0,
                    count: 0,
                    paths: Default::default(),
                },
                callback,
            )
        })
        .await;
        let revision = last_of(&status, |event| match event {
            LoreEvent::RepositoryStatusRevision(data) => Some(data.clone()),
            _ => None,
        })
        .expect("the status reports the revision");
        assert_eq!(
            (
                revision.remote_branch_exist,
                revision.is_local_ahead,
                revision.is_remote_ahead
            ),
            (1, 0, 0),
            "the instance is in sync with the remote"
        );
        let cloned = TempDir::new("store-faults-refused-cloned-");
        clone(&server, repository, cloned.path()).await;
        assert!(
            std::fs::read(cloned.path().join("large.uasset"))
                .expect("the cloned instance holds the file")
                == content,
            "the cloned instance reads back the bytes committed"
        );
    }

    /// Pushes content to `server` from a new instance at `dir`, then stages the same bytes under
    /// a second file, so that a commit of it asks the server to copy rather than upload.
    async fn held_under_two_files(server: &FaultServer, dir: &Path) {
        create(server, dir, Partition::from(uuid::Uuid::now_v7())).await;
        let mut content = vec![0u8; BLOB_SIZE];
        rand::rng().fill(&mut content[..]);
        write_file(dir, "first.bin", &content);
        stage_all(dir).await;
        commit(offline(dir), "Commit the content offline").await;
        let events = push_events_of(dir).await;
        let transferred = last_of(&events, |event| match event {
            LoreEvent::BranchPushFragmentEnd(data) => Some(data.bytes_transferred),
            _ => None,
        })
        .expect("the push reports the end of its fragment upload");
        assert!(
            transferred >= (BLOB_SIZE / 2) as u64,
            "the first push uploads the payload, transferred {transferred} of {BLOB_SIZE}"
        );
        std::fs::copy(dir.join("first.bin"), dir.join("second.bin"))
            .expect("the test copies the file");
        stage_all(dir).await;
    }

    /// `inner`, returning `SlowDown` for every copy and forwarding every other call.
    fn slowing_down_copies(inner: Arc<dyn ImmutableStore>) -> Arc<dyn ImmutableStore> {
        HookedImmutableStore::wrap(inner, |call, _, _| {
            if call == ImmutableCall::Copy {
                Err(StoreError::from(SlowDown))
            } else {
                Ok(())
            }
        })
    }

    /// A commit of content the server holds under another file, against a server that returns
    /// `SlowDown` for every copy, succeeds without uploading the payload: no copy lands, the
    /// throttled fragments are counted as not taken, and the payload stays in the local store.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_commit_keeps_a_throttled_copy_local() {
        lore_base::own_process!();
        retry_store_calls_once();
        let server = start_server(slowing_down_copies).await;
        let dir = TempDir::new("store-faults-throttled-commit-");
        held_under_two_files(&server, dir.path()).await;

        let events = commit(
            LoreGlobalArgs {
                stats: 1,
                ..globals(dir.path())
            },
            "Commit the same content under a second file",
        )
        .await;

        let fragments = last_of(&events, |event| match event {
            LoreEvent::RevisionCommitStats(data) => Some(data.fragments),
            _ => None,
        })
        .expect("the commit reports its stats");
        assert_eq!(fragments.remote_copy_writes, 0, "no throttled copy lands");
        assert!(
            fragments.remote_upload_failed > 0,
            "the throttled fragments are left local and counted as not taken, got {fragments:?}"
        );
        assert!(
            fragments.remote_put_bytes < (BLOB_SIZE / 10) as u64,
            "the throttled payload is not uploaded instead, got {fragments:?}"
        );
        assert!(
            fragments.local_payload_bytes >= (BLOB_SIZE / 2) as u64,
            "the payload is kept in the local store, got {fragments:?}"
        );
    }

    /// A push whose copy the server keeps returning `SlowDown` for fails with `SlowDown`, and
    /// doesn't upload the payload instead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_push_fails_when_its_copy_stays_throttled() {
        lore_base::own_process!();
        retry_store_calls_once();
        let server = start_server(slowing_down_copies).await;
        let dir = TempDir::new("store-faults-throttled-push-");
        held_under_two_files(&server, dir.path()).await;
        commit(
            offline(dir.path()),
            "Commit the same content under a second file",
        )
        .await;

        let (status, events) = push(dir.path()).await;

        assert_eq!(status, SlowDown::FFI_CODE);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, LoreEvent::Complete(_)))
                .count(),
            1,
            "the push completes once"
        );
        let transferred = last_of(&events, |event| match event {
            LoreEvent::BranchPushFragmentProgress(data) => Some(data.bytes_transferred),
            _ => None,
        })
        .expect("the push reports its fragment progress");
        assert!(
            transferred < (BLOB_SIZE / 10) as u64,
            "the throttled payload is not uploaded instead, transferred {transferred}"
        );
    }
}
