// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! What a mount asks of SWFS (`SWFSInit`) for the `[service.swfs]` settings it is made with.

use lore_revision::fs::swfs::api_interface::SwfsInterface;
use lore_revision::global::SwfsSettings;

#[test]
fn a_mount_asks_swfs_for_what_its_settings_say() {
    let init = SwfsInterface::init_of(&SwfsSettings {
        mount_limit: 64,
        num_write_threads: 3,
        num_callback_threads: 5,
        read_files: true,
        prefetch_mode: 2,
        prefetch_max_jobs: 7,
        prefetch_spread: false,
    });

    assert_eq!(
        (
            init.num_write_threads,
            init.num_callback_threads,
            init.prefetch_mode,
            init.prefetch_max_jobs,
            init.prefetch_spread,
        ),
        (3, 5, 2, 7, 0)
    );
    assert!(init.read_files.is_some());
}

#[test]
fn a_mount_gives_swfs_no_batch_read_where_its_settings_turn_it_off() {
    let init = SwfsInterface::init_of(&SwfsSettings {
        read_files: false,
        prefetch_spread: true,
        ..SwfsSettings::default()
    });

    assert!(init.read_files.is_none());
    assert_eq!(init.prefetch_spread, 1);
}

#[test]
fn a_mount_leaves_directory_readahead_off() {
    assert_eq!(
        SwfsInterface::init_of(&SwfsSettings::default()).dir_readahead,
        0
    );
}
