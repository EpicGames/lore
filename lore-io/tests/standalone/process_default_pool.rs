// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The pool size a process sets as its default. A process of its own: the default is set once per
//! process, and the pool size is read from the environment.

/// A process default above the ceiling asks for the ceiling, a second default is refused, and a
/// usable `LORE_IO_POOL_THREADS` takes precedence over the default, which an unusable one yields
/// to.
#[test]
fn a_process_default_is_clamped_set_once_and_overridden_by_the_variable() {
    lore_base::own_process!();
    // Safety: single-threaded, and nothing else in this process reads the environment.
    unsafe { std::env::remove_var("LORE_IO_POOL_THREADS") };
    assert_eq!(
        lore_io::requested_max_threads(),
        lore_io::pool::default_max_threads()
    );

    assert!(lore_io::set_default_max_threads(
        lore_io::pool::MAX_POOL_THREADS + 1
    ));
    assert_eq!(
        lore_io::requested_max_threads(),
        lore_io::pool::MAX_POOL_THREADS
    );
    assert!(!lore_io::set_default_max_threads(4));
    assert_eq!(
        lore_io::requested_max_threads(),
        lore_io::pool::MAX_POOL_THREADS
    );

    // Safety: as above.
    unsafe { std::env::set_var("LORE_IO_POOL_THREADS", "0") };
    assert_eq!(
        lore_io::requested_max_threads(),
        lore_io::pool::MAX_POOL_THREADS
    );

    // Safety: as above.
    unsafe { std::env::set_var("LORE_IO_POOL_THREADS", "8") };
    assert_eq!(lore_io::requested_max_threads(), 8);
}
