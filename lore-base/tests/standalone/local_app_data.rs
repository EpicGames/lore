// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Where Lore's configuration and data directories are on Windows, by the value of
//! `%LOCALAPPDATA%`, and which libraries finding them loads. A process of its own: it sets the
//! process's environment, and reads which libraries the process has loaded.
use std::path::Path;

use lore_base::directories::config_local_dir;
use lore_base::directories::data_local_dir;
use lore_base::directories::known_local_app_data;

/// Asserts that the configuration and data directories are Lore's folder in `local_app_data`.
fn assert_directories_in(local_app_data: &Path, case: &str) {
    let lore = local_app_data.join("Epic Games").join("lore");
    assert_eq!(
        config_local_dir(),
        Some(lore.join("config")),
        "{case}: configuration"
    );
    assert_eq!(data_local_dir(), Some(lore.join("data")), "{case}: data");
}

/// An absolute `%LOCALAPPDATA%` holds the directories, and finding them loads no shell library.
#[test]
fn the_variable_names_the_local_app_data_folder() {
    lore_base::own_process!();
    let local_app_data = Path::new(r"C:\lore-test\local-app-data");
    // SAFETY: nothing else in this process reads the environment concurrently.
    unsafe { std::env::set_var("LOCALAPPDATA", local_app_data) };

    assert_directories_in(local_app_data, "an absolute variable");
    // SAFETY: the name is a NUL-terminated wide string.
    let shell32 = unsafe {
        windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(windows_sys::w!("shell32.dll"))
    };
    assert!(shell32.is_null(), "the shell library is not loaded");
}

/// An unset, empty or relative `%LOCALAPPDATA%` leaves the directories in the folder Windows
/// reports.
#[test]
fn without_an_absolute_variable_the_known_folder_holds_the_directories() {
    lore_base::own_process!();
    let known = known_local_app_data().expect("Windows reports the folder");
    assert!(
        known.is_absolute(),
        "the folder Windows reports is absolute"
    );

    // SAFETY: nothing else in this process reads the environment concurrently.
    unsafe { std::env::remove_var("LOCALAPPDATA") };
    assert_directories_in(&known, "an unset variable");

    // SAFETY: as above.
    unsafe { std::env::set_var("LOCALAPPDATA", "") };
    assert_directories_in(&known, "an empty variable");

    // SAFETY: as above.
    unsafe { std::env::set_var("LOCALAPPDATA", r"relative\local-app-data") };
    assert_directories_in(&known, "a relative variable");
}
