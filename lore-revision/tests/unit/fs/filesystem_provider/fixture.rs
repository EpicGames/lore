// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use lore_revision::fs::filesystem_provider::CaseLookup;
use lore_revision::fs::filesystem_provider::FilesystemProvider;
use lore_revision::fs::filesystem_provider::FsError;
use lore_revision::fs::filesystem_provider::InstanceWriteOperationImpl;
use lore_revision::fs::filesystem_provider::StaticDispatchInstanceOperation;
use lore_revision::fs::filesystem_provider::test_util::CommittedCalls;
use lore_revision::fs::filesystem_provider::test_util::HoldCalls;
use lore_revision::fs::filesystem_provider::test_util::PathCall;
use lore_revision::fs::filesystem_provider::test_util::PathHook;
use lore_revision::fs::filesystem_provider::test_util::StoredCalls;
use lore_revision::fs::filesystem_provider::test_util::TestIdentity;
use lore_revision::fs::filesystem_provider::test_util::TestOperation;
use lore_revision::fs::os::OsFilesystem;
use lore_revision::node::NodeID;
use lore_revision::repository::RepositoryContext;
use parking_lot::Mutex;

use crate::helper::RepositoryContextCreationArgsExt;
use crate::helper::default_repository_creation_args;

#[derive(Default)]
pub struct TestFilesystemProvider {
    pub begin_count: Arc<AtomicUsize>,
    pub file_info_count: Arc<AtomicUsize>,
    pub holds_name_count: Arc<AtomicUsize>,
    pub names_folding_count: Arc<AtomicUsize>,
    pub finalize_events: Arc<Mutex<Vec<bool>>>,
    /// How many finalizes of its operations were told the work failed.
    pub failed_finalizes: Arc<AtomicUsize>,
    pub hold_calls: HoldCalls,
    pub warm_count: Arc<AtomicUsize>,
    pub stored_calls: StoredCalls,
    pub committed_calls: CommittedCalls,
    /// The directory file information and content are read from, where given.
    reads: Option<OsFilesystem>,
    /// Paths whose scan fails.
    pub failing_scans: Arc<Mutex<Vec<String>>>,
    /// Paths whose scan finds the named node stale.
    pub stale_on_scan: Arc<Mutex<Vec<(String, NodeID)>>>,
    /// Paths each recursive removal was asked for.
    pub removed: Arc<Mutex<Vec<String>>>,
    /// Paths each removal of an empty directory its operations were asked for.
    pub empty_directory_removals: Arc<Mutex<Vec<String>>>,
    /// How many directory creates its operations were asked for.
    pub directory_creates: Arc<AtomicUsize>,
    identity: TestIdentity,
    /// How many directories its operations read.
    pub directory_reads: Arc<AtomicUsize>,
    begin_fails: bool,
    finalize_fails: bool,
    committed_fails: bool,
    write_fails: bool,
    file_info_fails: bool,
    content_source_fails: bool,
    content_source_missing: bool,
    holds_paths: bool,
    holds_state: bool,
    hold_refuses: bool,
    /// What its operations answer for `case_lookup`.
    case_lookup: CaseLookup,
    /// The error that refuses each rename its operations are asked for, by the number asked for
    /// before it ([`TestOperation::refuses_rename`]).
    refuses_rename: Option<fn(usize) -> Option<FsError>>,
    /// What its operations await once they answer a call for a path
    /// ([`TestOperation::path_hook`]).
    path_hook: Option<PathHook>,
    /// Paths whose file information its operations answer with `Cancelled`.
    cancelled_file_infos: Vec<String>,
    /// Paths whose content its operations cannot compare with stored content.
    failing_comparisons: Vec<String>,
    /// Paths its operations cannot describe, shared by its operations
    /// ([`TestOperation::failing_file_infos`]).
    failing_file_infos: Arc<Mutex<Vec<String>>>,
}

impl TestFilesystemProvider {
    pub fn new() -> TestFilesystemProvider {
        Self::default()
    }

    /// This provider, its operations answering whether two paths name one entry as `identity`
    /// says.
    pub fn with_identity(self, identity: TestIdentity) -> TestFilesystemProvider {
        Self { identity, ..self }
    }

    /// This provider, its operations refusing each rename `refuses_rename` answers an error for,
    /// by the number of renames the operation was asked for before it, and carrying out the others
    /// in the directory it reads from.
    pub fn with_refused_renames(
        self,
        refuses_rename: fn(usize) -> Option<FsError>,
    ) -> TestFilesystemProvider {
        Self {
            refuses_rename: Some(refuses_rename),
            ..self
        }
    }

    /// This provider, its operations awaiting `path_hook` once they answer a call for a path.
    pub fn with_path_hook(self, path_hook: PathHook) -> TestFilesystemProvider {
        Self {
            path_hook: Some(path_hook),
            ..self
        }
    }

    /// This provider, its operations failing each lookup of `paths`, as a working tree that cannot
    /// describe them does.
    pub fn with_failing_file_infos(self, paths: &[&str]) -> TestFilesystemProvider {
        self.failing_file_infos
            .lock()
            .extend(paths.iter().map(|path| path.to_string()));
        self
    }

    /// This provider, its operations failing each lookup of `path` after the first that answers, as
    /// a working tree that cannot describe the path again does. It sets the path hook
    /// [`Self::with_path_hook`] sets: the later of the two takes the place of the earlier.
    pub fn describing_once(self, path: &str) -> TestFilesystemProvider {
        let failing = self.failing_file_infos.clone();
        let path = path.to_string();
        let path_hook: PathHook = Arc::new(move |call, looked_up| {
            if call == PathCall::FileInfo && looked_up.as_str() == path {
                failing.lock().push(path.clone());
            }
            Box::pin(async {})
        });
        Self {
            path_hook: Some(path_hook),
            ..self
        }
    }

    /// This provider, its operations answering `Cancelled` for the file information of `paths`.
    pub fn with_cancelled_file_infos(self, paths: &[&str]) -> TestFilesystemProvider {
        Self {
            cancelled_file_infos: paths.iter().map(|path| path.to_string()).collect(),
            ..self
        }
    }

    /// This provider, its operations failing to compare the content of `paths` with stored
    /// content.
    pub fn with_failing_comparisons(self, paths: &[&str]) -> TestFilesystemProvider {
        Self {
            failing_comparisons: paths.iter().map(|path| path.to_string()).collect(),
            ..self
        }
    }

    /// The provider, its operations answering `case_lookup` for how a walk finds a name held in
    /// another case.
    pub fn with_case_lookup(self, case_lookup: CaseLookup) -> TestFilesystemProvider {
        Self {
            case_lookup,
            ..self
        }
    }

    /// A provider that fails to begin an operation, as one whose filesystem will not freeze.
    pub fn failing_begin() -> TestFilesystemProvider {
        Self {
            begin_fails: true,
            ..Self::new()
        }
    }

    /// A provider whose operations record the finalize and then report it failed.
    pub fn failing_finalize() -> TestFilesystemProvider {
        Self {
            finalize_fails: true,
            ..Self::new()
        }
    }

    /// A provider whose operations cannot name the content at any path.
    pub fn failing_content_sources() -> TestFilesystemProvider {
        Self {
            content_source_fails: true,
            ..Self::new()
        }
    }

    /// A provider whose operations cannot describe any path.
    pub fn failing_file_info() -> TestFilesystemProvider {
        Self {
            file_info_fails: true,
            ..Self::new()
        }
    }

    /// A provider whose operations hold no file at any path, which they report naming no source.
    pub fn missing_content_sources() -> TestFilesystemProvider {
        Self {
            content_source_missing: true,
            ..Self::new()
        }
    }

    /// A provider whose operations report every write they are asked for as failed.
    pub fn failing_writes() -> TestFilesystemProvider {
        Self {
            write_fails: true,
            ..Self::new()
        }
    }

    /// A provider that reports every path as a file it holds, spelled as asked, which is
    /// what a caller resolving a path that exists reads.
    pub fn holding_every_path() -> TestFilesystemProvider {
        Self {
            holds_paths: true,
            ..Self::new()
        }
    }

    /// A provider that holds its state in a `State`, whose operations fail every write.
    pub fn holding_state() -> TestFilesystemProvider {
        Self {
            holds_state: true,
            write_fails: true,
            ..Self::new()
        }
    }

    /// A provider whose operations read file information and content from the directory
    /// `root`.
    pub fn reading(root: &Path) -> TestFilesystemProvider {
        Self {
            reads: Some(OsFilesystem::new(root)),
            ..Self::new()
        }
    }

    /// A provider holding its state whose operations read from `root`, as [`Self::reading`]'s do.
    pub fn holding_state_reading(root: &Path) -> TestFilesystemProvider {
        Self {
            holds_state: true,
            ..Self::reading(root)
        }
    }

    /// A provider holding its state, reading from `root`, whose operations report each
    /// `committed` call failed.
    pub fn holding_state_failing_committed(root: &Path) -> TestFilesystemProvider {
        Self {
            committed_fails: true,
            ..Self::holding_state_reading(root)
        }
    }

    /// A provider that holds its state, whose operations refuse each hold for local changes.
    pub fn refusing_holds() -> TestFilesystemProvider {
        Self {
            hold_refuses: true,
            ..Self::holding_state()
        }
    }

    pub fn begins(&self) -> usize {
        self.begin_count.load(Ordering::Acquire)
    }

    /// How many paths were looked up through operations this provider began.
    pub fn file_infos(&self) -> usize {
        self.file_info_count.load(Ordering::Acquire)
    }

    /// How many single-name lookups and directory reads a case resolution cost.
    pub fn name_lookups(&self) -> usize {
        self.holds_name_count.load(Ordering::Acquire)
    }

    pub fn directory_reads(&self) -> usize {
        self.names_folding_count.load(Ordering::Acquire)
    }
}

/// The calls an operation makes through a [`PathHook`], each with the path it answers for.
pub type RecordedCalls = Arc<Mutex<Vec<(PathCall, String)>>>;

/// The calls an operation makes through the hook this returns, each with the path it answers for,
/// and the hook, which records them.
pub fn recorded_calls() -> (RecordedCalls, PathHook) {
    let calls = RecordedCalls::default();
    let recorded = calls.clone();
    let hook: PathHook = Arc::new(move |call, path| {
        recorded.lock().push((call, path.as_str().to_string()));
        Box::pin(async {})
    });
    (calls, hook)
}

/// How many of `calls` are `call` for one of `paths`.
pub fn calls_of(calls: &[(PathCall, String)], call: &[PathCall], paths: &[&str]) -> usize {
    calls
        .iter()
        .filter(|(made, path)| call.contains(made) && paths.contains(&path.as_str()))
        .count()
}

/// A repository over `filesystem`, with the stores every context needs.
pub async fn test_repository(filesystem: Arc<TestFilesystemProvider>) -> Arc<RepositoryContext> {
    let (immutable_store, mutable_store, _context) =
        test_store_create().await.expect("Making test stores");
    test_repository_over(immutable_store, mutable_store, filesystem)
}

/// A repository over `immutable_store` and `mutable_store` whose filesystem provider is
/// `filesystem`, holding a write token as the context of a write command does.
pub fn test_repository_over(
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    filesystem: Arc<TestFilesystemProvider>,
) -> Arc<RepositoryContext> {
    Arc::new(
        read_only_repository_over(immutable_store, mutable_store, filesystem)
            .with_write_token(crate::helper::in_memory::token()),
    )
}

/// A repository over `immutable_store` and `mutable_store` whose filesystem provider is
/// `filesystem`, holding no write token, as the context of a command that only reads holds none.
pub(crate) fn read_only_repository_over(
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    filesystem: Arc<TestFilesystemProvider>,
) -> RepositoryContext {
    RepositoryContext::new(
        default_repository_creation_args(immutable_store, mutable_store)
            .with_filesystem_provider(filesystem),
    )
}

#[async_trait]
impl FilesystemProvider for TestFilesystemProvider {
    async fn begin_operation(&self) -> Result<Arc<InstanceWriteOperationImpl>, FsError> {
        self.begin_count.fetch_add(1, Ordering::AcqRel);
        if self.begin_fails {
            return Err(FsError::internal("the test provider fails to begin"));
        }
        Ok(Arc::new(InstanceWriteOperationImpl::new(
            StaticDispatchInstanceOperation::Test(TestOperation {
                file_info_count: self.file_info_count.clone(),
                path_hook: self.path_hook.clone(),
                reads_spellings: false,
                holds_name_count: self.holds_name_count.clone(),
                names_folding_count: self.names_folding_count.clone(),
                finalize_events: self.finalize_events.clone(),
                failed_finalizes: self.failed_finalizes.clone(),
                finalize_fails: self.finalize_fails,
                write_fails: self.write_fails,
                file_info_fails: self.file_info_fails,
                failing_file_infos: self.failing_file_infos.clone(),
                failing_comparisons: Arc::new(Mutex::new(self.failing_comparisons.clone())),
                cancelled_file_infos: Arc::new(Mutex::new(self.cancelled_file_infos.clone())),
                failing_spellings: Arc::default(),
                content_source_fails: self.content_source_fails,
                content_source_missing: self.content_source_missing,
                holds_paths: self.holds_paths,
                hold_calls: self.hold_calls.clone(),
                warm_count: self.warm_count.clone(),
                stored_calls: self.stored_calls.clone(),
                committed_calls: self.committed_calls.clone(),
                committed_fails: self.committed_fails,
                reads: self.reads.as_ref().map(OsFilesystem::begin_operation),
                hold_refuses: self.hold_refuses,
                failing_scans: self.failing_scans.clone(),
                stale_on_scan: self.stale_on_scan.clone(),
                removed: self.removed.clone(),
                identity: self.identity,
                case_lookup: self.case_lookup,
                directory_reads: self.directory_reads.clone(),
                directory_creates: self.directory_creates.clone(),
                empty_directory_removals: self.empty_directory_removals.clone(),
                rename_count: Arc::default(),
                refuses_rename: self.refuses_rename,
            }),
            self.holds_state,
        )))
    }

    fn holds_state(&self) -> bool {
        self.holds_state
    }
}

pub async fn test_store_create() -> Result<
    (
        std::sync::Arc<dyn lore_storage::ImmutableStore>,
        std::sync::Arc<dyn lore_storage::MutableStore>,
        std::sync::Arc<lore_revision::interface::ExecutionContext>,
    ),
    lore_storage::StoreError,
> {
    let execution = setup_test_execution();
    lore_base::runtime::LORE_CONTEXT
        .scope(execution, async move {
            let immutable = lore_storage::local::immutable_store::create(
                None::<&str>, /* No on disk path, in-memory only */
                lore_storage::local::immutable_store::ImmutableStoreCreateOptions::none(),
                false, /* Do not deserialize all buckets on start */
                lore_storage::local::immutable_store::ImmutableStoreSettings::default(),
            )
            .await?;
            let mutable: std::sync::Arc<dyn lore_storage::MutableStore> =
                lore_storage::local::mutable_store::create(
                    None::<&str>, /* No on disk path, in-memory only */
                    lore_storage::MutableStoreSettings::default(),
                    immutable.clone(),
                )
                .await?;
            Ok((immutable, mutable, lore_revision::lore::execution_context()))
        })
        .await
}

pub fn setup_test_execution() -> std::sync::Arc<lore_revision::interface::ExecutionContext> {
    test_execution_with(lore_revision::interface::LoreGlobalArgs::default())
}

/// An execution whose global arguments are `args`.
pub fn test_execution_with(
    args: lore_revision::interface::LoreGlobalArgs,
) -> std::sync::Arc<lore_revision::interface::ExecutionContext> {
    std::sync::Arc::new(
        lore_revision::interface::ExecutionContext::new_client_with_user_id(
            args,
            lore_revision::relay::EventDispatcher::no_dispatch(),
            "test-user".to_string(),
        ),
    )
}
