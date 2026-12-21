// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The directories that hold Lore's configuration and data for the user on this machine.
//!
//! On Windows both are below the user's local application data folder, which `%LOCALAPPDATA%`
//! names. Reading the variable keeps the shell library, and the user interface libraries it loads,
//! out of the process.

use std::path::PathBuf;

pub const STORE_APP_NAME: &str = "lore";

#[cfg(target_family = "windows")]
pub const ORGANIZATION: &str = "Epic Games";

#[cfg(target_family = "unix")]
pub const ORGANIZATION: &str = "epicgames";

/// The directory of Lore's configuration for the user on this machine, or `None` where the user
/// has none.
pub fn config_local_dir() -> Option<PathBuf> {
    #[cfg(target_family = "unix")]
    {
        Some(project_directories()?.config_local_dir().to_path_buf())
    }
    #[cfg(target_family = "windows")]
    {
        Some(project_local_app_data()?.join("config"))
    }
}

/// The directory of Lore's data for the user on this machine, or `None` where the user has none.
pub fn data_local_dir() -> Option<PathBuf> {
    #[cfg(target_family = "unix")]
    {
        Some(project_directories()?.data_local_dir().to_path_buf())
    }
    #[cfg(target_family = "windows")]
    {
        Some(project_local_app_data()?.join("data"))
    }
}

#[cfg(target_family = "unix")]
fn project_directories() -> Option<directories::ProjectDirs> {
    directories::ProjectDirs::from("com", ORGANIZATION, STORE_APP_NAME)
}

/// Lore's folder in the user's local application data folder.
#[cfg(target_family = "windows")]
fn project_local_app_data() -> Option<PathBuf> {
    let mut folder = local_app_data()?;
    folder.push(ORGANIZATION);
    folder.push(STORE_APP_NAME);
    Some(folder)
}

/// The user's local application data folder: `%LOCALAPPDATA%` where it holds an absolute path,
/// else the folder Windows reports. Windows sets the variable to that folder when it builds the
/// user's environment, so the two differ only where the process's environment names another
/// folder, set by the user or inherited, and then the variable wins.
#[cfg(target_family = "windows")]
fn local_app_data() -> Option<PathBuf> {
    match std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        Some(folder) if folder.is_absolute() => Some(folder),
        _ => known_local_app_data(),
    }
}

/// The local application data folder `SHGetKnownFolderPath` reports. The first call loads the
/// shell library, and the COM library that frees the path, rather than the binary importing them,
/// and they stay loaded with one reference each.
#[lore_macro::test_pub]
#[cfg(target_family = "windows")]
fn known_local_app_data() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt as _;
    use std::sync::OnceLock;

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Foundation::S_OK;
    use windows_sys::Win32::UI::Shell::FOLDERID_LocalAppData;
    use windows_sys::Win32::UI::Shell::KF_FLAG_DEFAULT;
    use windows_sys::core::GUID;
    use windows_sys::core::HRESULT;
    use windows_sys::core::PWSTR;

    type GetKnownFolderPath =
        unsafe extern "system" fn(*const GUID, u32, HANDLE, *mut PWSTR) -> HRESULT;
    type TaskMemFree = unsafe extern "system" fn(*const std::ffi::c_void);
    type Export = unsafe extern "system" fn() -> isize;

    static EXPORTS: OnceLock<Option<(GetKnownFolderPath, TaskMemFree)>> = OnceLock::new();
    let (get_known_folder_path, task_mem_free) = (*EXPORTS.get_or_init(|| {
        let get_known_folder_path = system_export(
            windows_sys::w!("shell32.dll"),
            windows_sys::s!("SHGetKnownFolderPath"),
        )?;
        let task_mem_free = system_export(
            windows_sys::w!("combase.dll"),
            windows_sys::s!("CoTaskMemFree"),
        )?;
        // SAFETY: the exports have these signatures.
        Some(unsafe {
            (
                std::mem::transmute::<Export, GetKnownFolderPath>(get_known_folder_path),
                std::mem::transmute::<Export, TaskMemFree>(task_mem_free),
            )
        })
    }))?;
    let mut path: PWSTR = std::ptr::null_mut();
    // SAFETY: the call writes a path it allocates, or null, through a valid pointer.
    let result = unsafe {
        get_known_folder_path(
            &FOLDERID_LocalAppData,
            KF_FLAG_DEFAULT as u32,
            std::ptr::null_mut(),
            &raw mut path,
        )
    };
    let folder = (result == S_OK).then(|| {
        // SAFETY: on success the path is a NUL-terminated string.
        let wide = unsafe { std::slice::from_raw_parts(path, crate::fs::win_path::wcslen(path)) };
        PathBuf::from(std::ffi::OsString::from_wide(wide))
    });
    // SAFETY: the caller frees the path whether the call succeeded or not, and null is allowed.
    unsafe { task_mem_free(path.cast_const().cast()) };
    folder
}

/// The export `name` of the system library `library`, which is loaded from the system directory
/// and stays loaded, or `None` where the library or the export is missing.
#[cfg(target_family = "windows")]
fn system_export(
    library: windows_sys::core::PCWSTR,
    name: windows_sys::core::PCSTR,
) -> windows_sys::Win32::Foundation::FARPROC {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    use windows_sys::Win32::System::LibraryLoader::LOAD_LIBRARY_SEARCH_SYSTEM32;
    use windows_sys::Win32::System::LibraryLoader::LoadLibraryExW;

    // SAFETY: the name is a NUL-terminated wide string, and no file handle is passed.
    let module =
        unsafe { LoadLibraryExW(library, std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if module.is_null() {
        return None;
    }
    // SAFETY: the module is loaded, and the name is a NUL-terminated string.
    unsafe { GetProcAddress(module, name) }
}
