// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A process of its own: whether the process has armed the checks only tests run, which decides
//! for the whole process whether the store lock counts the operations a span covers.
use lore_base::test_util::TempDir;
use lore_base::test_util::arm_test_checks;
use lore_storage::local::store_lock::Intent;
use lore_storage::local::store_lock::StoreLock;

/// A process that has made no scratch space counts no operation a span covers, and checks none,
/// as a build without `test-util` does; once it has made some, an operation counted outside any
/// span fails.
#[test]
fn only_a_process_that_armed_the_test_checks_counts_covered_operations() {
    lore_base::own_process!();
    let lock = StoreLock::new(env!("CARGO_MANIFEST_DIR"), true).expect("a lock on the crate");

    assert!(lock.covered(Intent::Read).is_none());
    assert!(lock.covered(Intent::Write).is_none());

    let _scratch = TempDir::new("lore-storage-covered-operations-");
    let counted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drop(lock.covered(Intent::Read));
    }));
    assert!(
        counted.is_err(),
        "an operation counted outside its span fails"
    );
}

/// A process a test starts that makes no scratch space, such as a store client of the
/// multi-process store tests, counts the operations a span covers once it arms the test checks.
#[test]
fn a_process_that_arms_the_test_checks_without_scratch_space_counts_covered_operations() {
    lore_base::own_process!();
    let lock = StoreLock::new(env!("CARGO_MANIFEST_DIR"), true).expect("a lock on the crate");

    arm_test_checks();
    let counted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drop(lock.covered(Intent::Read));
    }));

    assert!(
        counted.is_err(),
        "an operation counted outside its span fails"
    );
}
