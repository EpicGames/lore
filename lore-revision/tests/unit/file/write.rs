// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#[cfg(not(target_os = "windows"))]
use std::path::Path;

#[cfg(not(target_os = "windows"))]
use lore_revision::file::write::*;

#[test]
#[cfg(not(target_os = "windows"))]
fn destination_inside_repo_without_token_is_write_required() {
    let result = check_destination_access(Path::new("/a/b"), "/a/b/payload.bin", None);
    assert!(matches!(result, Err(WriteError::WriteRequired(_))));
}

#[test]
#[cfg(not(target_os = "windows"))]
fn destination_outside_repo_without_token_is_ok() {
    let result = check_destination_access(Path::new("/a/b"), "/c/payload.bin", None);
    assert!(result.is_ok());
}

/// Writes `path` of `fixture` at `revision` to `destination`, outside the working tree, in a call
/// that `call` cancels.
async fn write_in_call(
    fixture: &crate::helper::TestRepository,
    path: &str,
    revision: &str,
    destination: &std::path::Path,
    call: lore_revision::runtime::Cancellation,
) -> Result<(), lore_revision::file::write::WriteError> {
    lore_base::runtime::LORE_CONTEXT
        .scope(
            crate::helper::cancellable_test_execution(call),
            lore_revision::file::write::write_file_boxed(
                fixture.repository.clone(),
                None,
                fixture.path.join(path).display().to_string(),
                destination.display().to_string(),
                lore_revision::file::write::WriteFileOptions {
                    revision: Some(revision.to_string()),
                },
            ),
        )
        .await
}

/// A write of a file at a revision named by an offset from another, cancelled in the walk that
/// resolves the offset, fails as cancelled and writes nothing.
#[tokio::test]
async fn a_write_cancelled_while_it_resolves_its_revision_fails_as_cancelled() {
    use lore_base::cancellation::test_util;

    crate::helper::with_fixture(async |fixture| {
        crate::helper::test_file_write(&fixture.path.join("file.txt"), b"first");
        crate::helper::test_commit_tree(&fixture, "first").await;
        crate::helper::test_file_write(&fixture.path.join("file.txt"), b"second");
        let second = crate::helper::test_commit_tree(&fixture, "second")
            .await
            .revision();
        let revision = format!("{second}~1");
        let output = lore_base::test_util::TempDir::new("lore-write-cancelled-resolving-");

        let call = lore_revision::runtime::Cancellation::new();
        let counting = test_util::start_sweep(&call, 0);
        let counted = write_in_call(
            &fixture,
            "file.txt",
            &revision,
            &output.path().join("counted.txt"),
            call,
        )
        .await;
        test_util::end_sweep(&counting);
        assert!(counted.is_ok(), "{counted:?}");
        let site = counting
            .sites()
            .into_iter()
            .find(|site| crate::helper::in_the_resolve(site.file()))
            .expect("the resolve checks");

        let destination = output.path().join("stopped.txt");
        let call = lore_revision::runtime::Cancellation::new();
        let stopping = test_util::start_sweep_at(&call, site);
        let stopped = write_in_call(&fixture, "file.txt", &revision, &destination, call).await;
        test_util::end_sweep(&stopping);

        assert!(
            matches!(
                stopped,
                Err(lore_revision::file::write::WriteError::Cancelled(_))
            ),
            "{stopped:?}"
        );
        assert!(!destination.exists(), "the cancelled write writes nothing");
    })
    .await;
}

/// A write of a file at a revision named by an offset past the first revision fails as the
/// revision not found, with the trace of the resolution's failure.
#[tokio::test]
async fn a_write_at_an_offset_past_the_first_revision_fails_with_the_trace_of_the_resolve() {
    crate::helper::with_fixture(async |fixture| {
        crate::helper::test_file_write(&fixture.path.join("file.txt"), b"first");
        let first = crate::helper::test_commit_tree(&fixture, "first")
            .await
            .revision();
        let output = lore_base::test_util::TempDir::new("lore-write-past-the-first-");

        let written = write_in_call(
            &fixture,
            "file.txt",
            &format!("{first}~1000"),
            &output.path().join("file.txt"),
            lore_revision::runtime::Cancellation::new(),
        )
        .await;

        let Err(lore_revision::file::write::WriteError::RevisionNotFound(not_found)) = &written
        else {
            panic!("{written:?}");
        };
        assert!(
            not_found
                .trace()
                .locations()
                .iter()
                .any(|at| crate::helper::in_the_resolve(at.file)),
            "{:?}",
            not_found.trace()
        );
    })
    .await;
}

/// A write into the working tree through a context that holds no token of its own uses the
/// token the caller passes.
#[tokio::test]
async fn a_write_into_the_working_tree_through_a_context_holding_no_token_takes_the_token_passed() {
    use crate::helper::RepositoryContextCreationArgsExt;

    let (immutable_store, mutable_store, execution) = crate::helper::test_store_create()
        .await
        .expect("Failed to create stores");

    #[allow(clippy::disallowed_methods)]
    lore_base::runtime::runtime()
        .spawn(
            lore_base::runtime::LORE_CONTEXT.scope(execution, async move {
                let instance = crate::helper::test_repository_create(
                    immutable_store,
                    mutable_store,
                    lore_revision::lore::RepositoryId::from(uuid::Uuid::now_v7()),
                )
                .await;
                crate::helper::test_file_write(&instance.path.join("file.txt"), b"first");
                let first = crate::helper::test_commit_tree(&instance, "first")
                    .await
                    .revision();
                let holding_none =
                    std::sync::Arc::new(lore_revision::repository::RepositoryContext::new(
                        crate::helper::default_repository_creation_args(
                            instance.repository.immutable_store(),
                            instance.repository.mutable_store.clone(),
                        )
                        .with_path(&instance.path)
                        .with_id(instance.repository.id)
                        .with_instance_id(instance.repository.instance_id),
                    ));
                assert!(holding_none.try_write_token().is_none());
                let destination = instance.path.join("copy.txt");

                lore_revision::file::write::write_file_boxed(
                    holding_none,
                    Some(&instance.write_token),
                    instance.path.join("file.txt").display().to_string(),
                    destination.display().to_string(),
                    lore_revision::file::write::WriteFileOptions {
                        revision: Some(first.to_string()),
                    },
                )
                .await
                .expect("The write succeeded");

                assert_eq!(
                    std::fs::read(&destination).expect("The destination was written"),
                    b"first"
                );
            }),
        )
        .await
        .expect("Test task failed");
}
