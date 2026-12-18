// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
// A fixture builds filesystem state directly, outside any repository; what these
// test is how the provider reads it.
#![allow(clippy::disallowed_methods)]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use lore_base::error::LocalModifications;
use lore_base::error::WriteRequired;
use lore_error_set::prelude::*;
use lore_revision::fs::filesystem_provider::CaseLookup;
use lore_revision::fs::filesystem_provider::DirectoryEntry;
use lore_revision::fs::filesystem_provider::FileInfo;
use lore_revision::fs::filesystem_provider::FilesystemDiffIntent;
use lore_revision::fs::filesystem_provider::FilesystemDiffTree;
use lore_revision::fs::filesystem_provider::FilesystemProvider;
use lore_revision::fs::filesystem_provider::FsError;
use lore_revision::fs::filesystem_provider::HoldOptions;
use lore_revision::fs::filesystem_provider::InstanceOperation;
use lore_revision::fs::filesystem_provider::InstanceOperationImpl;
use lore_revision::fs::filesystem_provider::InstanceWriteOperation;
use lore_revision::fs::filesystem_provider::StaticDispatchInstanceOperation;
use lore_revision::fs::filesystem_provider::create_empty_directory;
use lore_revision::fs::filesystem_provider::test_util::CommittedCalls;
use lore_revision::fs::filesystem_provider::test_util::HoldCalls;
use lore_revision::fs::filesystem_provider::test_util::PathHook;
use lore_revision::fs::filesystem_provider::test_util::StoredCalls;
use lore_revision::fs::filesystem_provider::test_util::TestIdentity;
use lore_revision::fs::filesystem_provider::test_util::TestOperation;
use lore_revision::fs::filesystem_provider::with_operation;
use lore_revision::fs::filesystem_provider::with_operation_if;
use lore_revision::fs::filesystem_provider::with_read_operation;
use lore_revision::fs::filesystem_provider::with_write_operation;
use lore_revision::fs::os::OsFilesystem;
use lore_revision::infer::ConflictMarkers;
use lore_revision::lore::RepositoryId;
use lore_revision::node::NodeID;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryError;
use lore_revision::state::State;
use lore_revision::util::path::RelativePath;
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
fn read_only_repository_over(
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
    async fn begin_operation(&self) -> Result<Arc<InstanceOperationImpl>, FsError> {
        self.begin_count.fetch_add(1, Ordering::AcqRel);
        if self.begin_fails {
            return Err(FsError::internal("the test provider fails to begin"));
        }
        Ok(Arc::new(InstanceOperationImpl::new(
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
                failing_file_infos: Arc::default(),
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

#[tokio::test]
async fn one_operation_covers_every_repository_in_the_filesystem() {
    let (immutable_store, mutable_store, _context) =
        test_store_create().await.expect("Making test stores");
    let filesystem = Arc::new(TestFilesystemProvider::new());
    let parent = Arc::new(RepositoryContext::new(
        default_repository_creation_args(immutable_store, mutable_store)
            .with_filesystem_provider(filesystem.clone()),
    ));
    let link = parent.to_link_context(RepositoryId::from([1; 16])).await;

    assert!(
        Arc::ptr_eq(&parent.file_system(), &link.file_system()),
        "A link takes its parent's provider, which is what makes one operation cover both"
    );

    let operation = parent.file_system().begin_operation().await.unwrap();

    assert_eq!(
        1,
        filesystem.begins(),
        "The tree began more than one operation"
    );
    assert_eq!(Vec::<bool>::new(), *(filesystem.finalize_events.lock()));

    operation.finalize().await.expect("Finalize failed");

    assert_eq!(1, filesystem.begins());
    assert_eq!(vec![false], *(filesystem.finalize_events.lock()));
}

#[tokio::test]
async fn work_that_needs_no_operation_opens_none() {
    let filesystem = Arc::new(TestFilesystemProvider::new());
    let repository = test_repository(filesystem.clone()).await;

    let handed: Option<()> =
        with_operation_if(repository.file_system(), false, async |operation| {
            Ok::<_, FsError>(operation.map(|_| ()))
        })
        .await
        .expect("The work succeeded");

    assert!(
        handed.is_none(),
        "Work that needs no operation was handed one"
    );
    assert_eq!(0, filesystem.begins());
    assert!(
        filesystem.finalize_events.lock().is_empty(),
        "An operation that was never opened was finalized"
    );
}

#[tokio::test]
async fn work_that_needs_an_operation_opens_one_and_finalizes_it() {
    let filesystem = Arc::new(TestFilesystemProvider::new());
    let repository = test_repository(filesystem.clone()).await;

    let handed: Option<()> = with_operation_if(repository.file_system(), true, async |operation| {
        Ok::<_, FsError>(operation.map(|_| ()))
    })
    .await
    .expect("The work succeeded");

    assert!(
        handed.is_some(),
        "Work that needs an operation was handed none"
    );
    assert_eq!(1, filesystem.begins());
    assert_eq!(vec![false], *(filesystem.finalize_events.lock()));
}

#[tokio::test]
async fn a_failing_operation_is_still_finalized_where_one_was_needed() {
    let filesystem = Arc::new(TestFilesystemProvider::new());
    let repository = test_repository(filesystem.clone()).await;

    let result: Result<(), FsError> =
        with_operation_if(repository.file_system(), true, async |_operation| {
            Err(FsError::internal("Work failed"))
        })
        .await;

    result.expect_err("The work's error should be reported");
    assert_eq!(
        vec![false],
        *(filesystem.finalize_events.lock()),
        "A failed operation was left unfinalized"
    );
}

#[tokio::test]
async fn a_failing_write_operation_is_still_finalized() {
    let filesystem = Arc::new(TestFilesystemProvider::new());
    let repository = test_repository(filesystem.clone()).await;

    failing_work_is_finalized(
        &filesystem,
        with_write_operation(&repository, async |_operation| failing_work()),
    )
    .await;
}

#[tokio::test]
async fn a_successful_write_operation_reports_its_value() {
    let filesystem = Arc::new(TestFilesystemProvider::new());
    let repository = test_repository(filesystem.clone()).await;

    successful_work_reports_its_value(
        &filesystem,
        with_write_operation(&repository, async |_operation| successful_work()),
    )
    .await;
}

#[tokio::test]
async fn an_operation_that_wrote_finalizes_as_changed() {
    let filesystem = Arc::new(TestFilesystemProvider::new());
    let repository = test_repository(filesystem.clone()).await;

    with_write_operation(&repository, async |operation| {
        operation.create_dir_all(&relative("written")).await
    })
    .await
    .expect("The work succeeded");

    assert_eq!(
        vec![true],
        *(filesystem.finalize_events.lock()),
        "A write the operation performed was not reported to the finalize"
    );
}

#[tokio::test]
async fn an_operation_that_only_read_finalizes_as_unchanged() {
    let filesystem = Arc::new(TestFilesystemProvider::new());
    let repository = test_repository(filesystem.clone()).await;

    with_read_operation(repository.file_system(), async |operation| {
        operation.file_info(&relative("read")).await.map(|_| ())
    })
    .await
    .expect("The work succeeded");

    assert_eq!(
        vec![false],
        *(filesystem.finalize_events.lock()),
        "A read was reported to the finalize as a write"
    );
}

/// A context that holds no write token is refused a write operation, on the test provider and on
/// the OS provider. The test provider begins nothing.
#[tokio::test]
async fn a_write_operation_is_refused_without_the_write_token() {
    let (immutable_store, mutable_store, _context) =
        test_store_create().await.expect("Making test stores");
    let filesystem = Arc::new(TestFilesystemProvider::new());
    let repository = read_only_repository_over(immutable_store, mutable_store, filesystem.clone());

    let refused: Result<(), RepositoryError> =
        with_write_operation(&repository, async |_operation| Ok(())).await;

    assert!(
        matches!(refused, Err(RepositoryError::WriteRequired(_))),
        "{refused:?}"
    );
    assert_eq!(0, filesystem.begins());

    let dir = lore_base::test_util::TempDir::new("lore-fs-provider-write-token-");
    let (immutable_store, mutable_store, _context) =
        test_store_create().await.expect("Making test stores");
    let on_disk = RepositoryContext::new(
        default_repository_creation_args(immutable_store, mutable_store)
            .with_filesystem_provider(Arc::new(OsFilesystem::new(dir.path()))),
    );
    let refused: Result<(), FsError> =
        with_write_operation(&on_disk, async |_operation| Ok(())).await;
    assert!(
        matches!(refused, Err(FsError::WriteRequired(_))),
        "{refused:?}"
    );
}

/// A `WriteRequired` that another error set forwards into `FsError` keeps its kind. It does not
/// become an internal error.
#[test]
fn a_write_required_forwarded_into_fs_error_keeps_its_kind() {
    let refused: Result<(), RepositoryError> = Err(WriteRequired.into());

    let forwarded = refused
        .forward_any::<FsError>("Forwarding the refusal")
        .expect_err("The refusal is an error");

    assert!(
        matches!(forwarded, FsError::WriteRequired(_)),
        "{forwarded:?}"
    );
}

/// A context that holds no write token is handed a read operation.
#[tokio::test]
async fn a_read_operation_needs_no_write_token() {
    let (immutable_store, mutable_store, _context) =
        test_store_create().await.expect("Making test stores");
    let filesystem = Arc::new(TestFilesystemProvider::new());
    let repository = read_only_repository_over(immutable_store, mutable_store, filesystem.clone());

    with_read_operation(repository.file_system(), async |operation| {
        operation.file_info(&relative("read")).await.map(|_| ())
    })
    .await
    .expect("The read succeeded");

    assert_eq!(1, filesystem.begins());
    assert_eq!(vec![false], *(filesystem.finalize_events.lock()));
    assert_eq!(0, filesystem.failed_finalizes.load(Ordering::Acquire));
}

/// A read operation whose work fails is still finalized.
#[tokio::test]
async fn a_failing_read_operation_is_still_finalized() {
    let filesystem = Arc::new(TestFilesystemProvider::new());
    let repository = test_repository(filesystem.clone()).await;

    failing_work_is_finalized(
        &filesystem,
        with_read_operation(repository.file_system(), async |_operation| failing_work()),
    )
    .await;
}

#[tokio::test]
async fn with_operation_finalizes_a_failing_operation() {
    let filesystem = Arc::new(TestFilesystemProvider::new());
    let repository = test_repository(filesystem.clone()).await;

    failing_work_is_finalized(
        &filesystem,
        with_operation(repository.file_system(), async |_operation| failing_work()),
    )
    .await;
}

#[tokio::test]
async fn with_operation_reports_the_value_of_successful_work() {
    let filesystem = Arc::new(TestFilesystemProvider::new());
    let repository = test_repository(filesystem.clone()).await;

    successful_work_reports_its_value(
        &filesystem,
        with_operation(repository.file_system(), async |_operation| {
            successful_work()
        }),
    )
    .await;
}

/// A write that failed leaves the same stale cache behind as one that succeeded, so what
/// the operation was asked for is what it reports.
#[tokio::test]
async fn an_operation_whose_write_failed_finalizes_as_changed() {
    let filesystem = Arc::new(TestFilesystemProvider::failing_writes());
    let repository = test_repository(filesystem.clone()).await;

    let result: Result<(), FsError> = with_write_operation(&repository, async |operation| {
        operation.create_dir_all(&relative("written")).await
    })
    .await;

    result.expect_err("The write failed");
    assert_eq!(vec![true], *(filesystem.finalize_events.lock()));
}

/// Holding a revision changes what the provider serves, as a write does.
#[tokio::test]
async fn an_operation_that_held_a_revision_finalizes_as_changed() {
    let filesystem = Arc::new(TestFilesystemProvider::holding_state());
    let repository = test_repository(filesystem.clone()).await;

    with_write_operation(&repository, async |operation| {
        operation
            .hold_state(repository.clone(), State::new(), HoldOptions::default())
            .await
    })
    .await
    .expect("The hold succeeded");

    assert_eq!(vec![true], *(filesystem.finalize_events.lock()));
}

/// A dry run changes nothing the provider serves.
#[tokio::test]
async fn an_operation_that_held_a_revision_in_a_dry_run_finalizes_unchanged() {
    let filesystem = Arc::new(TestFilesystemProvider::holding_state());
    let repository = test_repository(filesystem.clone()).await;

    with_write_operation(&repository, async |operation| {
        operation
            .hold_state(
                repository.clone(),
                State::new(),
                HoldOptions {
                    dry_run: true,
                    ..Default::default()
                },
            )
            .await
    })
    .await
    .expect("The hold succeeded");

    assert_eq!(vec![false], *(filesystem.finalize_events.lock()));
}

/// An OS operation holds no `State`, and refuses to hold a revision.
#[tokio::test]
async fn an_os_operation_refuses_to_hold_a_revision() {
    let dir = lore_base::test_util::TempDir::new("lore-fs-provider-hold-state-");
    let operation = os_operation(dir.path()).await;
    assert!(!operation.holds_state());

    let repository = test_repository(Arc::new(TestFilesystemProvider::new())).await;
    let refused = operation
        .hold_state(repository, State::new(), HoldOptions::default())
        .await;
    assert!(matches!(refused, Err(FsError::Internal(_))), "{refused:?}");
}

/// A provider that holds no `State` refuses to hold a revision, records nothing, and its
/// operation finalizes unchanged.
#[tokio::test]
async fn a_refused_hold_finalizes_unchanged() {
    let filesystem = Arc::new(TestFilesystemProvider::new());
    let repository = test_repository(filesystem.clone()).await;

    let refused = with_write_operation(&repository, async |operation| {
        operation
            .hold_state(repository.clone(), State::new(), HoldOptions::default())
            .await
    })
    .await;

    assert!(matches!(refused, Err(FsError::Internal(_))), "{refused:?}");
    assert!(filesystem.hold_calls.lock().is_empty());
    assert_eq!(vec![false], *(filesystem.finalize_events.lock()));
}

/// A provider built with `holding_state()` reports it holds its state, and its operation records
/// the target revision and the options it was given.
#[tokio::test]
async fn a_holding_test_operation_records_the_target_and_options() {
    let filesystem = Arc::new(TestFilesystemProvider::holding_state());
    let repository = test_repository(filesystem.clone()).await;
    let operation = filesystem.begin_operation().await.expect("an operation");
    assert!(operation.holds_state());

    let target = State::new();
    target.set_revision(lore_base::types::Hash::from_u64(2));
    let options = HoldOptions {
        keep_local: true,
        ..Default::default()
    };

    operation
        .hold_state(repository, target.clone(), options)
        .await
        .expect("a holding test operation always succeeds");

    assert_eq!(
        vec![(target.revision(), options)],
        *filesystem.hold_calls.lock()
    );
}

#[tokio::test]
async fn a_finalize_failure_is_reported_where_the_work_succeeded() {
    let filesystem = Arc::new(TestFilesystemProvider::failing_finalize());
    let repository = test_repository(filesystem.clone()).await;

    let result: Result<(), FsError> =
        with_write_operation(&repository, async |_operation| Ok(())).await;

    result.expect_err("A finalize failure should be reported");
}

#[tokio::test]
async fn the_works_error_is_reported_ahead_of_a_finalize_failure() {
    let filesystem = Arc::new(TestFilesystemProvider::failing_finalize());
    let repository = test_repository(filesystem.clone()).await;

    works_error_is_reported(with_write_operation(&repository, async |_operation| {
        Err(LocalModifications.into())
    }))
    .await;
}

#[tokio::test]
async fn a_read_operations_finalize_failure_is_reported_where_the_work_succeeded() {
    let filesystem = Arc::new(TestFilesystemProvider::failing_finalize());
    let repository = test_repository(filesystem.clone()).await;

    let result: Result<(), FsError> =
        with_read_operation(repository.file_system(), async |_operation| Ok(())).await;

    result.expect_err("A finalize failure should be reported");
}

#[tokio::test]
async fn a_read_operations_work_error_is_reported_ahead_of_a_finalize_failure() {
    let filesystem = Arc::new(TestFilesystemProvider::failing_finalize());
    let repository = test_repository(filesystem.clone()).await;

    works_error_is_reported(with_read_operation(
        repository.file_system(),
        async |_operation| Err(LocalModifications.into()),
    ))
    .await;
}

/// Work that fails.
fn failing_work() -> Result<(), FsError> {
    Err(FsError::internal("Work failed"))
}

/// Awaits `run`, the run of failing work on `filesystem`. The work's error is reported, and the
/// operation is finalized once and told the work failed.
async fn failing_work_is_finalized(
    filesystem: &TestFilesystemProvider,
    run: impl Future<Output = Result<(), FsError>>,
) {
    run.await.expect_err("The work's error should be reported");
    assert_eq!(
        vec![false],
        *(filesystem.finalize_events.lock()),
        "A failed operation was left unfinalized"
    );
    assert_eq!(1, filesystem.failed_finalizes.load(Ordering::Acquire));
}

/// The value [`successful_work`] returns.
const SUCCESSFUL_WORKS_VALUE: u32 = 7;

/// Work that succeeds.
fn successful_work() -> Result<u32, FsError> {
    Ok(SUCCESSFUL_WORKS_VALUE)
}

/// Awaits `run`, the run of [`successful_work`] on `filesystem`. The run reports the work's value,
/// and the operation is begun once, finalized once as unchanged, and not told the work failed.
async fn successful_work_reports_its_value(
    filesystem: &TestFilesystemProvider,
    run: impl Future<Output = Result<u32, FsError>>,
) {
    assert_eq!(
        SUCCESSFUL_WORKS_VALUE,
        run.await.expect("The work succeeded")
    );
    assert_eq!(1, filesystem.begins());
    assert_eq!(vec![false], *(filesystem.finalize_events.lock()));
    assert_eq!(0, filesystem.failed_finalizes.load(Ordering::Acquire));
}

/// Awaits `run`, the run of work that fails with `LocalModifications` on a provider whose
/// finalize fails too. The work's error is the one reported.
async fn works_error_is_reported(run: impl Future<Output = Result<(), FsError>>) {
    let error = run.await.expect_err("The work failed");
    assert!(
        matches!(error, FsError::LocalModifications(_)),
        "The finalize failure displaced the work's error: {error:?}"
    );
}

/// Work that finalizes its operation itself leaves its run no finalize to make. The run reports
/// an error, and the operation is finalized once.
#[tokio::test]
async fn a_run_reports_that_its_work_finalized_the_operation() {
    let filesystem = Arc::new(TestFilesystemProvider::new());
    let repository = test_repository(filesystem.clone()).await;

    let result: Result<(), FsError> =
        with_read_operation(repository.file_system(), async |operation| {
            operation.finalize().await
        })
        .await;

    result.expect_err("The run found its operation finalized");
    assert_eq!(vec![false], *(filesystem.finalize_events.lock()));
}

/// `TestOperation` panics when the walk is reached, so the diff returning at all is
/// the assertion: a filter-excluded path is answered without an operation.
#[tokio::test]
async fn an_excluded_path_reaches_no_operation() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Making test stores");
    lore_base::runtime::LORE_CONTEXT
        .scope(execution, async move {
            let mut filter = lore_revision::filter::Filter::default();
            filter
                .ignore
                .add_exclusion("secret")
                .expect("exclusion rule");
            let repository = Arc::new(RepositoryContext::new(
                default_repository_creation_args(immutable_store, mutable_store)
                    .with_filesystem_provider(Arc::new(TestFilesystemProvider::new()))
                    .with_filter(Arc::new(filter)),
            ));
            let operation = repository.file_system().begin_operation().await.unwrap();
            let state = State::new();
            let tree = || FilesystemDiffTree {
                repository: repository.clone(),
                state: state.clone(),
            };
            let mut changes = lore_revision::state::diff_filesystem(
                &operation,
                tree(),
                tree(),
                Some(
                    lore_revision::util::path::RelativePath::new_from_initial_path("secret")
                        .expect("path"),
                ),
                lore_revision::filter::FilterMode::Full,
                FilesystemDiffIntent::Report,
                Arc::new(Vec::new()),
            )
            .await
            .expect("An excluded path is not an error");

            assert!(
                changes.next().await.is_none(),
                "An excluded path reported changes"
            );
            let stats = changes
                .finish()
                .await
                .expect("An excluded path is not an error");
            assert_eq!(0, stats.file_add.load(std::sync::atomic::Ordering::Relaxed));
        })
        .await;
}

/// The walk hands this to every component above a staged path, so it has to report
/// a directory that holds nothing a directory node would store.
#[test]
fn a_directory_info_is_an_existing_directory_with_no_content() {
    let info = FileInfo::Directory;
    assert!(info.exists());
    assert!(info.is_dir());
    assert!(!info.is_file());
    assert_eq!(0, info.size());
    assert_eq!(0, info.mtime());
}

/// The mode read straight off the metadata, which is the path [`FileInfo::mode`] has to
/// reproduce for a node staged either way to land the same one: the user's executable bit on
/// Unix, and none on a platform without one.
fn metadata_to_mode(metadata: &std::fs::Metadata, previous: u16) -> u16 {
    #[cfg(target_family = "unix")]
    let executable = {
        use std::os::unix::fs::PermissionsExt;
        Some(metadata.permissions().mode() & 0o100 != 0)
    };
    #[cfg(not(target_family = "unix"))]
    let executable = None;
    lore_revision::util::fs::mode_from_observed(metadata.is_file(), executable, previous)
}

/// A node staged from a `FileInfo` has to land the size, time and mode a node
/// staged from the metadata itself would, since the two are the same walk before
/// and after the file information became the currency between them. A directory
/// states none of what a file stores, which is none of what a directory node takes.
#[test]
fn file_information_answers_what_the_metadata_helpers_answer() {
    let dir = lore_base::test_util::TempDir::new("lore-fs-provider-test-");
    let path = dir.path().join("file");
    std::fs::write(&path, b"content").expect("write");

    let check = |path: &Path| {
        let metadata = std::fs::metadata(path).expect("metadata");
        let info = FileInfo::from_metadata(&metadata);
        assert_eq!(metadata.len(), info.size());
        assert_eq!(lore_revision::util::fs::file_mtime(&metadata), info.mtime());
        assert_eq!(metadata.is_dir(), info.is_dir());
        assert_eq!(metadata.is_file(), info.is_file());
        for previous in [0, lore_revision::node::NodeFileMode::Executable.bits()] {
            assert_eq!(
                metadata_to_mode(&metadata, previous),
                info.mode(previous),
                "mode for {} from previous {previous}",
                path.display()
            );
        }
    };

    check(&path);

    let metadata = std::fs::metadata(dir.path()).expect("metadata");
    let directory = FileInfo::from_metadata(&metadata);
    assert_eq!(FileInfo::Directory, directory);
    for previous in [0, lore_revision::node::NodeFileMode::Executable.bits()] {
        assert_eq!(
            metadata_to_mode(&metadata, previous),
            directory.mode(previous),
            "mode for a directory from previous {previous}"
        );
    }

    #[cfg(target_family = "unix")]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("set executable");
        check(&path);
        let info = FileInfo::from_metadata(&std::fs::metadata(&path).expect("metadata"));
        assert_eq!(
            lore_revision::node::NodeFileMode::Executable.bits(),
            info.mode(0),
            "an executable file reports the bit whatever the node held"
        );
    }
}

/// A stat reads the same way on every platform: anything but a file or a directory holds
/// nothing the repository tracks, the user's executable bit alone is the file's, no mode
/// leaves the bit unobserved, and a time before the Unix epoch reads as zero.
#[test]
fn file_information_reads_every_kind_of_stat() {
    use std::time::Duration;
    use std::time::SystemTime;

    use lore_io::Stat;
    use lore_io::StatKind;

    let at = SystemTime::UNIX_EPOCH + Duration::from_millis(1_500);
    let stat = |kind, mode, modified| Stat {
        kind,
        len: 7,
        modified,
        mode,
        reparse_point: false,
    };
    let file = |executable, mtime| FileInfo::File {
        executable,
        size: 7,
        mtime,
    };

    assert_eq!(
        FileInfo::NotExist,
        FileInfo::from_stat(&stat(StatKind::Other, Some(0o100_644), Some(at)))
    );
    assert_eq!(
        FileInfo::Directory,
        FileInfo::from_stat(&stat(StatKind::Directory, Some(0o040_755), Some(at)))
    );
    assert_eq!(
        file(Some(true), 1_500),
        FileInfo::from_stat(&stat(StatKind::File, Some(0o100_744), Some(at)))
    );
    assert_eq!(
        file(Some(false), 1_500),
        FileInfo::from_stat(&stat(StatKind::File, Some(0o100_655), Some(at)))
    );
    assert_eq!(
        file(None, 1_500),
        FileInfo::from_stat(&stat(StatKind::File, None, Some(at)))
    );
    assert_eq!(
        file(None, 0),
        FileInfo::from_stat(&stat(
            StatKind::File,
            None,
            Some(SystemTime::UNIX_EPOCH - Duration::from_secs(1))
        ))
    );
}

/// The forwarder routes a lookup to the operation rather than refusing one, which
/// is what lets a test observe the paths an operation was asked about.
#[tokio::test]
async fn a_lookup_through_an_operation_is_counted() {
    let filesystem = Arc::new(TestFilesystemProvider::new());
    let operation = filesystem.begin_operation().await.expect("an operation");
    let path = RelativePath::new_from_initial_path("a/b").expect("path");

    let info = operation
        .file_info(&path)
        .await
        .expect("a lookup is answered");

    assert!(!info.exists());
    assert_eq!(1, filesystem.file_infos());
}

/// Whether content is diffable is derived from its source, so a provider that cannot name the
/// content reports its error rather than answering.
#[tokio::test]
async fn diffability_of_content_that_cannot_be_named_reports_the_error() {
    lore_base::runtime::LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let filesystem = TestFilesystemProvider::failing_content_sources();
            let operation = filesystem.begin_operation().await.expect("an operation");

            let diffable = operation.infer_is_diffable(&relative("unnamed")).await;

            assert!(
                matches!(diffable, Err(FsError::Internal(_))),
                "{diffable:?}"
            );
        })
        .await;
}

/// Whether content holds conflict markers is derived from its source, so a provider that cannot
/// name the content reports its error rather than answering.
#[tokio::test]
async fn conflict_markers_in_content_that_cannot_be_named_report_the_error() {
    lore_base::runtime::LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let filesystem = TestFilesystemProvider::failing_content_sources();
            let operation = filesystem.begin_operation().await.expect("an operation");

            let conflicted = operation.infer_is_conflicted(&relative("unnamed")).await;

            assert!(
                matches!(conflicted, Err(FsError::Internal(_))),
                "{conflicted:?}"
            );
        })
        .await;
}

/// A path holding no file is neither diffable nor conflicted: content a provider reports not found
/// is answered rather than failing the caller.
#[tokio::test]
async fn content_reported_not_found_is_neither_diffable_nor_conflicted() {
    lore_base::runtime::LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let filesystem = TestFilesystemProvider::missing_content_sources();
            let operation = filesystem.begin_operation().await.expect("an operation");
            let path = relative("absent");

            assert!(
                !operation
                    .infer_is_diffable(&path)
                    .await
                    .expect("a path holding no file is an answer")
            );
            assert_eq!(
                operation
                    .infer_is_conflicted(&path)
                    .await
                    .expect("a path holding no file is an answer"),
                ConflictMarkers::NoFile
            );
        })
        .await;
}

/// An operation rooted at `root`, which is what a caller names its paths against.
async fn os_operation(root: &Path) -> Arc<InstanceOperationImpl> {
    FilesystemProvider::begin_operation(&lore_revision::fs::os::OsFilesystem::new(root))
        .await
        .expect("beginning an operation over the OS filesystem")
}

fn relative(path: &str) -> RelativePath {
    RelativePath::new_from_initial_path(path).expect("relative path")
}

#[tokio::test]
async fn a_missing_directory_is_created_with_its_ancestors() {
    let dir = lore_base::test_util::TempDir::new("lore-fs-provider-empty-dir-");
    let operation = os_operation(dir.path()).await;

    create_empty_directory::<FsError>(&operation, &relative("outer/inner"))
        .await
        .expect("an empty directory is created");

    assert!(dir.path().join("outer").join("inner").is_dir());
}

#[tokio::test]
async fn a_directory_already_there_is_the_state_asked_for() {
    let dir = lore_base::test_util::TempDir::new("lore-fs-provider-empty-dir-");
    let operation = os_operation(dir.path()).await;
    std::fs::create_dir_all(dir.path().join("held")).expect("create directory");

    create_empty_directory::<FsError>(&operation, &relative("held"))
        .await
        .expect("a directory already there is accepted");

    assert!(dir.path().join("held").is_dir());
}

/// A file standing where a directory belongs is reported rather than passed over: the
/// caller holds a directory and has nothing to put in the file's place.
#[tokio::test]
async fn a_file_standing_where_the_directory_belongs_is_reported() {
    let dir = lore_base::test_util::TempDir::new("lore-fs-provider-empty-dir-");
    let operation = os_operation(dir.path()).await;
    std::fs::write(dir.path().join("held"), b"content").expect("write file");

    create_empty_directory::<FsError>(&operation, &relative("held"))
        .await
        .expect_err("a file standing there is not the state asked for");

    assert!(
        dir.path().join("held").is_file(),
        "the file standing there was replaced"
    );
}

/// The calls a [`renaming_operation`] made.
#[derive(Default)]
struct RenameCalls {
    file_infos: Arc<AtomicUsize>,
    creates: Arc<AtomicUsize>,
    renames: Arc<AtomicUsize>,
}

impl RenameCalls {
    /// How many lookups, directory creates and renames were asked for, in that order.
    fn counts(&self) -> (usize, usize, usize) {
        (
            self.file_infos.load(Ordering::Acquire),
            self.creates.load(Ordering::Acquire),
            self.renames.load(Ordering::Acquire),
        )
    }
}

/// An operation over the working tree at `root` that refuses each rename `refuses_rename`
/// answers an error for, and fails each directory create where `write_fails`, with the calls it
/// makes.
fn renaming_operation(
    root: &Path,
    refuses_rename: fn(usize) -> Option<FsError>,
    write_fails: bool,
) -> (InstanceOperationImpl, RenameCalls) {
    let calls = RenameCalls::default();
    let operation = InstanceOperationImpl::new(
        StaticDispatchInstanceOperation::Test(TestOperation {
            reads: Some(OsFilesystem::new(root).begin_operation()),
            file_info_count: calls.file_infos.clone(),
            directory_creates: calls.creates.clone(),
            rename_count: calls.renames.clone(),
            refuses_rename: Some(refuses_rename),
            write_fails,
            ..TestOperation::default()
        }),
        false,
    );
    (operation, calls)
}

/// A working tree holding the file `x` and the directory `a`.
fn tree_with_x_and_a() -> lore_base::test_util::TempDir {
    let dir = lore_base::test_util::TempDir::new("lore-fs-provider-rename-");
    std::fs::create_dir(dir.path().join("a")).expect("create directory");
    std::fs::write(dir.path().join("x"), b"x").expect("write file");
    dir
}

/// A rename into a directory the working tree holds is the rename alone: no lookup and no create.
#[tokio::test]
async fn a_rename_whose_parent_exists_is_the_rename_alone() {
    let dir = tree_with_x_and_a();
    let (operation, calls) = renaming_operation(dir.path(), |_| None, false);

    operation
        .rename_creating_parent(&relative("x"), &relative("a/x"))
        .await
        .expect("the rename");

    assert_eq!(calls.counts(), (0, 0, 1));
    assert!(dir.path().join("a/x").is_file());
}

/// A rename into directories the working tree lacks creates them and renames again.
#[tokio::test]
async fn a_rename_into_a_missing_parent_creates_it() {
    let dir = tree_with_x_and_a();
    let (operation, calls) = renaming_operation(dir.path(), |_| None, false);

    operation
        .rename_creating_parent(&relative("x"), &relative("a/b/c/x"))
        .await
        .expect("the rename");

    let (_, creates, renames) = calls.counts();
    assert_eq!((creates, renames), (1, 2));
    assert!(dir.path().join("a/b/c/x").is_file());
    assert!(!dir.path().join("x").exists());
}

/// A rename into missing directories that fails again answers the second rename's error and
/// removes the directories it created, and only those.
#[tokio::test]
async fn a_failed_rename_into_a_missing_parent_removes_what_it_created() {
    let dir = tree_with_x_and_a();
    let (operation, calls) = renaming_operation(
        dir.path(),
        |asked| {
            Some(if asked == 0 {
                FsError::internal("the first rename is refused")
            } else {
                lore_base::error::FileNotFound {
                    resource: "x".to_string(),
                }
                .into()
            })
        },
        false,
    );

    let failed = operation
        .rename_creating_parent(&relative("x"), &relative("a/b/c/x"))
        .await
        .expect_err("the second rename is refused");

    assert!(failed.is_file_not_found(), "answered {failed}");
    let (_, creates, renames) = calls.counts();
    assert_eq!((creates, renames), (1, 2));
    assert!(
        dir.path().join("a").is_dir(),
        "the directory held before stays"
    );
    assert!(
        !dir.path().join("a/b").exists(),
        "a created directory stays"
    );
    assert!(dir.path().join("x").is_file());
}

/// A refused rename into a directory the working tree holds answers its refusal and creates
/// nothing.
#[tokio::test]
async fn a_refused_rename_whose_parent_exists_creates_nothing() {
    let dir = tree_with_x_and_a();
    let (operation, calls) = renaming_operation(
        dir.path(),
        |_| {
            Some(
                lore_base::error::FileNotFound {
                    resource: "x".to_string(),
                }
                .into(),
            )
        },
        false,
    );

    let refused = operation
        .rename_creating_parent(&relative("x"), &relative("a/x"))
        .await
        .expect_err("the rename is refused");

    assert!(refused.is_file_not_found(), "answered {refused}");
    let (_, creates, renames) = calls.counts();
    assert_eq!((creates, renames), (0, 1));
    assert!(dir.path().join("x").is_file());
}

/// A directory renamed into directories the working tree lacks moves whole, by one rename into the
/// directories created, rather than child by child.
#[cfg(unix)]
#[tokio::test]
async fn a_directory_renamed_into_a_missing_parent_moves_whole() {
    use std::os::unix::fs::MetadataExt;

    let dir = lore_base::test_util::TempDir::new("lore-fs-provider-rename-");
    std::fs::create_dir(dir.path().join("moved")).expect("create directory");
    std::fs::write(dir.path().join("moved").join("child"), b"child").expect("write file");
    let inode = |path: &str| {
        std::fs::metadata(dir.path().join(path))
            .expect("the directory")
            .ino()
    };
    let before = inode("moved");
    let operation = os_operation(dir.path()).await;

    operation
        .rename_creating_parent(&relative("moved"), &relative("a/b/moved"))
        .await
        .expect("the rename");

    assert_eq!(inode("a/b/moved"), before);
    assert!(dir.path().join("a/b/moved/child").is_file());
    assert!(!dir.path().join("moved").exists());
}

/// A refused rename of a source the working tree does not hold answers its refusal and creates
/// nothing, though the directory it lands in is missing.
#[tokio::test]
async fn a_refused_rename_of_a_missing_source_creates_nothing() {
    let dir = tree_with_x_and_a();
    let (operation, calls) = renaming_operation(dir.path(), |_| None, false);

    operation
        .rename_creating_parent(&relative("y"), &relative("a/b/y"))
        .await
        .expect_err("the source is missing");

    let (_, creates, renames) = calls.counts();
    assert_eq!((creates, renames), (0, 1));
    assert!(!dir.path().join("a/b").exists());
}

/// A rename into missing directories whose create fails answers the create's error and renames
/// no more.
#[tokio::test]
async fn a_rename_whose_missing_parent_cannot_be_created_fails() {
    let dir = tree_with_x_and_a();
    let (operation, calls) = renaming_operation(dir.path(), |_| None, true);

    operation
        .rename_creating_parent(&relative("x"), &relative("a/b/x"))
        .await
        .expect_err("the create fails");

    let (_, creates, renames) = calls.counts();
    assert_eq!((creates, renames), (1, 1));
    assert!(!dir.path().join("a/b").exists());
    assert!(dir.path().join("x").is_file());
}

/// Every entry the operation lists at `path`, which is what a caller collecting a directory
/// before acting on it reads, in name order so a test can name the entry it means.
async fn read_all(operation: &InstanceOperationImpl, path: &str) -> Vec<DirectoryEntry> {
    let mut listing = operation
        .read_directory(&relative(path))
        .await
        .expect("a directory is listed");
    let mut entries = vec![];
    while let Some(entry) = listing.next().await {
        entries.push(entry.expect("an entry is described"));
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    entries
}

#[tokio::test]
async fn a_directory_lists_the_children_it_holds() {
    let dir = lore_base::test_util::TempDir::new("lore-fs-provider-listing-");
    let operation = os_operation(dir.path()).await;
    std::fs::create_dir_all(dir.path().join("held").join("inner")).expect("create directory");
    std::fs::write(dir.path().join("held").join("file.txt"), b"content").expect("write file");

    let entries = read_all(&operation, "held").await;

    assert_eq!(
        vec!["file.txt", "inner"],
        entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<&str>>()
    );
    assert_eq!(
        7,
        entries[0].info.size(),
        "an entry carries what the listing measured at the name"
    );
    assert_eq!(
        lore_storage::hash::hash_string("file.txt"),
        entries[0].name_hash,
        "an entry carries the hash of the name it names"
    );
    assert!(entries[1].info.is_dir());
}

/// A listing describes the children the repository tracks and passes over the rest: a link
/// is left out rather than described as what it points at.
#[cfg(target_family = "unix")]
#[tokio::test]
async fn a_listing_passes_over_what_the_repository_holds_nothing_for() {
    let dir = lore_base::test_util::TempDir::new("lore-fs-provider-listing-");
    let operation = os_operation(dir.path()).await;
    let held = dir.path().join("held");
    std::fs::create_dir_all(&held).expect("create directory");
    std::fs::write(held.join("file.txt"), b"content").expect("write file");
    std::os::unix::fs::symlink(held.join("file.txt"), held.join("link.txt"))
        .expect("create symlink");

    let entries = read_all(&operation, "held").await;

    assert_eq!(
        vec!["file.txt"],
        entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<&str>>()
    );
}

/// A name that is not text is reported rather than passed over: it hashes to a node the tree
/// does not hold, so nothing can be done with it that is not a guess.
///
/// This covers the listing end to end, which takes a filesystem willing to hold such a name.
/// One enforcing UTF-8 -- ZFS with `utf8only=on`, APFS -- refuses it in the write below,
/// before any of the code under test runs, and the test steps aside there rather than
/// reporting that limit as a failure of the listing.
/// [`crate::fs::os::a_listed_name_that_is_not_text_is_reported`] covers the same
/// reporting from an assembled entry, so the invariant stays covered on such a filesystem.
#[cfg(target_family = "unix")]
#[tokio::test]
async fn a_name_that_is_not_text_is_reported() {
    use std::os::unix::ffi::OsStrExt;

    let dir = lore_base::test_util::TempDir::new("lore-fs-provider-listing-");
    let operation = os_operation(dir.path()).await;
    let held = dir.path().join("held");
    std::fs::create_dir_all(&held).expect("create directory");
    let name = held.join(std::ffi::OsStr::from_bytes(b"\xff"));
    // Any failure here is the filesystem refusing the name: the write is the same one the
    // neighbouring tests do, so a temp directory that could not be written to at all would
    // take those with it rather than showing up only here.
    if std::fs::write(&name, b"content").is_err() {
        return;
    }

    let mut listing = operation
        .read_directory(&relative("held"))
        .await
        .expect("a directory is listed");

    assert!(
        listing.next().await.expect("an entry").is_err(),
        "a name that is not text is reported"
    );
}

#[tokio::test]
async fn an_empty_directory_lists_nothing() {
    let dir = lore_base::test_util::TempDir::new("lore-fs-provider-listing-");
    let operation = os_operation(dir.path()).await;
    std::fs::create_dir_all(dir.path().join("held")).expect("create directory");

    assert!(read_all(&operation, "held").await.is_empty());
}

/// A path holding no directory is reported where it is read, rather than answering as a
/// directory holding nothing.
#[tokio::test]
async fn a_path_holding_no_directory_is_reported() {
    let dir = lore_base::test_util::TempDir::new("lore-fs-provider-listing-");
    let operation = os_operation(dir.path()).await;
    std::fs::write(dir.path().join("held"), b"content").expect("write file");

    assert!(
        operation.read_directory(&relative("held")).await.is_err(),
        "a file holds no children"
    );
    assert!(
        operation
            .read_directory(&relative("missing"))
            .await
            .is_err(),
        "a path holding nothing holds no children"
    );
}

#[tokio::test]
async fn finalizing_twice_is_refused() {
    let filesystem = Arc::new(TestFilesystemProvider::new());
    let repository = test_repository(filesystem.clone()).await;

    let operation = repository.file_system().begin_operation().await.unwrap();
    operation.finalize().await.expect("Finalize failed");
    operation
        .finalize()
        .await
        .expect_err("A second finalize should be refused");

    assert_eq!(
        vec![false],
        *(filesystem.finalize_events.lock()),
        "The refused finalize reached the filesystem"
    );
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
