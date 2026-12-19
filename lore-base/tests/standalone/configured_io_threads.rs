// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The syscall pool a process's configuration sizes. A process of its own: the core runtime and the
//! syscall pool are built once per process, from the settings and environment they read then.
use lore_base::runtime::*;

/// The syscall pool size the settings name.
const IO_THREADS: usize = 32;

/// A core runtime built with `io_threads` set asks for that many syscall threads in place of the
/// pool's formula, and the pool the process builds runs that many.
#[test]
fn configured_io_threads_size_the_syscall_pool() {
    lore_base::own_process!();
    // Safety: single-threaded, before any runtime exists, and nothing else in this process reads
    // the environment concurrently.
    unsafe {
        std::env::remove_var("LORE_IO_POOL_THREADS");
        std::env::remove_var("LORE_MAX_THREADS");
    }

    let _core = runtime_with_settings(Some(TokioSettings {
        io_threads: Some(IO_THREADS),
        ..TokioSettings::default()
    }));

    assert_eq!(lore_io::requested_max_threads(), IO_THREADS);
    assert_eq!(thread_counts().io, IO_THREADS);
    assert_eq!(lore_io::pool_stats().max_threads, IO_THREADS);
}
