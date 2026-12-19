// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! What a mount asks of SWFS (`SWFSInit`) for the `[service.swfs]` settings it is made with, and
//! what it reports when SWFS mounts nothing.

use lore_revision::fs::swfs::api_interface::MountRefusal;
use lore_revision::fs::swfs::api_interface::SwfsInterface;
use lore_revision::global::SwfsSettings;
use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
use windows_sys::Win32::Foundation::ERROR_BUSY;
use windows_sys::Win32::Foundation::ERROR_NO_SYSTEM_RESOURCES;
use windows_sys::Win32::Foundation::ERROR_SERVICE_DISABLED;
use windows_sys::Win32::Foundation::ERROR_SERVICE_DOES_NOT_EXIST;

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
        driver_cache_mb: 2048,
        driver_cache_idle_minutes: 10,
        driver_listing_cache_mb: 4096,
        driver_listing_idle_seconds: 600,
        mapped_write_notify_ms: 1000,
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
    assert_eq!(
        (
            init.driver_cache_mb,
            init.driver_cache_idle_minutes,
            init.driver_listing_cache_mb,
            init.driver_listing_idle_seconds,
            init.mapped_write_notify_ms,
        ),
        (2048, 10, 4096, 600, 1000)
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

#[test]
fn a_mount_leaves_the_features_that_change_its_paths_or_its_store_off() {
    let init = SwfsInterface::init_of(&SwfsSettings::default());

    assert_eq!(
        (
            init.named_streams,
            init.hard_links,
            init.symbolic_links,
            init.change_journal,
            init.dev_drive,
            init.mapped_write_notify_ms,
        ),
        (0, 0, 0, 0, 0, 0)
    );
}

#[test]
fn a_mount_leaves_the_driver_caches_to_size_themselves() {
    let init = SwfsInterface::init_of(&SwfsSettings::default());

    assert_eq!(
        (
            init.driver_cache_mb,
            init.driver_listing_cache_mb,
            init.driver_listing_idle_seconds,
            init.driver_cache_idle_minutes,
            init.driver_small_cache_gb,
            init.source_dir_time,
        ),
        (0, 0, 0, 0, 0, 0)
    );
}

#[test]
fn a_mount_swfs_gave_no_handle_for_is_refused_for_what_the_last_error_says() {
    assert_eq!(
        [
            ERROR_NO_SYSTEM_RESOURCES,
            ERROR_SERVICE_DOES_NOT_EXIST,
            ERROR_ACCESS_DENIED,
            ERROR_BUSY,
        ]
        .map(SwfsInterface::mount_refusal),
        [
            MountRefusal::DriverFull,
            MountRefusal::DriverNotInstalled,
            MountRefusal::DriverNotLoaded,
            MountRefusal::DriveBusy,
        ]
    );
}

#[test]
fn a_mount_refused_with_any_other_error_keeps_it_as_why_the_driver_did_not_start() {
    assert_eq!(
        SwfsInterface::mount_refusal(ERROR_SERVICE_DISABLED),
        MountRefusal::DriverDidNotStart(ERROR_SERVICE_DISABLED)
    );
}
