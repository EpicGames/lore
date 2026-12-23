// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! What a command run through `run_command_keeping_stores_for` keeps of its stores for the command
//! after it.
//!
//! In a process that does not retain stores, the command keeps its stores and their claims for the
//! window it is given, so the next commands reuse them, and a keep-alive the caller asks for is kept
//! as asked. In a process that retains stores, it keeps them as every call there does: without their
//! claims, for the process's own window.
//!
//! The repositories are in the sandbox of the copy of this binary that runs the scenario, which the
//! test removes once the copy has exited: the stores a scenario keeps stay open until then.

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use lore::call_delegation::run_command_keeping_stores_for;
use lore_base::runtime::runtime_flush_guarded;
use lore_base::test_util::own_process::test_in;
use lore_revision::interface::LoreGlobalArgs;

/// A path for a repository in the sandbox of the copy of this binary running the scenario, created
/// empty.
fn repository_in_sandbox(name: &str) -> PathBuf {
    let done = std::env::var_os(super::CHILD_DONE).expect("runs in a copy of this binary");
    let path = Path::new(&done)
        .parent()
        .expect("the sandbox holds the done marker")
        .join(name);
    std::fs::create_dir(&path).expect("creates the repository's directory");
    path
}

/// Lists the staged layers under `globals` through [`run_command_keeping_stores_for`], keeping the
/// stores for `seconds`. The call blocks on the runtime, so it runs on a thread of its own.
fn list_staged_layers_keeping_stores(globals: LoreGlobalArgs, seconds: u64) {
    let status = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                run_command_keeping_stores_for(
                    globals,
                    lore::layer::LoreLayerListStagedArgs {}.into(),
                    None,
                    seconds,
                )
            })
            .join()
            .expect("the call's thread")
    });
    assert_eq!(status, 0, "listing the staged layers");
}

/// Waits until a window of [`super::ENDING_WINDOW_SECONDS`] that began before the wait has ended.
async fn wait_past_ending_window() {
    tokio::time::sleep(Duration::from_secs(2 * super::ENDING_WINDOW_SECONDS)).await;
}

/// **Calls after one that kept its stores open neither store**, in a process that does not retain
/// stores, and the kept stores keep their claims. The first call is made before counting: the
/// repository's creation can leave its stores in use by its closing flush, which the first call may
/// find.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn calls_after_one_that_kept_its_stores_open_none_without_retention() {
    lore_base::own_process!();
    super::in_child(
        &test_in(
            module_path!(),
            "calls_after_one_that_kept_its_stores_open_none_without_retention",
        ),
        false,
        || async {
            let repository = repository_in_sandbox("kept");
            let stores = super::create_repository(&repository).await;
            let list = || {
                list_staged_layers_keeping_stores(
                    super::globals(&repository, false),
                    super::WINDOW_SECONDS,
                );
            };

            list();
            let loads = stores
                .loads_of(async {
                    list();
                    list();
                })
                .await;
            assert_eq!(
                loads,
                [0, 0],
                "the calls after the first load neither store"
            );
            assert_eq!(
                stores.held(),
                [true, true],
                "the kept stores keep their claims"
            );
        },
    )
    .await;
}

/// **A keep-alive the caller asks for is kept as asked**, in a process that does not retain stores:
/// the claims are still held after the shorter window the call was given has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_keep_alive_the_caller_asks_for_is_kept_as_asked() {
    lore_base::own_process!();
    super::in_child(
        &test_in(
            module_path!(),
            "a_keep_alive_the_caller_asks_for_is_kept_as_asked",
        ),
        false,
        || async {
            let repository = repository_in_sandbox("asked");
            let stores = super::create_repository(&repository).await;

            list_staged_layers_keeping_stores(
                super::globals(&repository, true),
                super::ENDING_WINDOW_SECONDS,
            );
            wait_past_ending_window().await;
            assert_eq!(
                stores.held(),
                [true, true],
                "the caller's window holds the claims"
            );
        },
    )
    .await;
}

/// **A process that retains stores keeps them for its own window, without their claims**: the next
/// call loads neither store after the shorter window the call was given has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retaining_process_keeps_the_stores_for_its_own_window() {
    lore_base::own_process!();
    super::in_child(
        &test_in(
            module_path!(),
            "a_retaining_process_keeps_the_stores_for_its_own_window",
        ),
        true,
        || async {
            let repository = repository_in_sandbox("retained");
            let stores = super::create_repository(&repository).await;

            list_staged_layers_keeping_stores(
                super::globals(&repository, false),
                super::ENDING_WINDOW_SECONDS,
            );
            runtime_flush_guarded().await;
            assert_eq!(stores.held(), [false, false], "no claim is kept");
            wait_past_ending_window().await;
            assert_eq!(
                stores.loads_of(super::read(&repository)).await,
                [0, 0],
                "the next call reuses both stores"
            );
        },
    )
    .await;
}
