// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::ffi::CString;
use std::ffi::c_char;

use lore_revision::fs::filesystem_provider::FileInfo;
use lore_revision::fs::swfs::api_interface::swfs_api::SWFSFile;
use lore_revision::fs::swfs::file::SwfsFile;
use lore_revision::fs::swfs::file::SwfsFileArray;

#[test]
fn swfs_file_sizing() {
    let files = SwfsFileArray::new(vec![
        SwfsFile::new(CString::new("a").unwrap(), &FileInfo::NotExist, None).unwrap(),
        SwfsFile::new(CString::new("b").unwrap(), &FileInfo::NotExist, None).unwrap(),
    ]);
    let file_a = files.array_ptr();
    unsafe {
        let file_b = (*file_a).next;
        assert!(std::ptr::addr_eq(file_a.offset(1), file_b));
        assert_eq!(size_of::<SwfsFile>(), size_of::<SWFSFile>());
        assert_eq!(*(*file_a).path, 'a' as c_char);
        assert_eq!(*(*file_a).path.offset(1), '\0' as c_char);
        assert_eq!(*(*file_b).path, 'b' as c_char);
        assert_eq!(*(*file_b).path.offset(1), '\0' as c_char);
    }
}

/// SWFS gives a time to what a client gives none, so no entry carries the time Lore recorded
/// for its file.
#[test]
fn an_entry_carries_no_time() {
    let recorded = FileInfo::File {
        executable: None,
        size: 7,
        mtime: 1_700_000_000_000,
    };
    for info in [recorded, FileInfo::Directory] {
        let file = SwfsFile::new(CString::new("entry").unwrap(), &info, None).unwrap();
        assert_eq!(file.file().finfo.time_create, 0);
        assert_eq!(file.file().finfo.time_write, 0);
        assert_eq!(file.file().finfo.size, info.size());
    }
}

/// A listing gives a file the times SWFS itself reported for it, which the entry then carries
/// as they are.
#[test]
fn set_times_gives_an_entry_the_times_it_is_to_keep() {
    let mut file = SwfsFile::new(CString::new("f").unwrap(), &FileInfo::NotExist, None).unwrap();

    file.set_times(133_000_000_000_000_001, 134_000_000_000_000_002);

    assert_eq!(file.file().finfo.time_create, 133_000_000_000_000_001);
    assert_eq!(file.file().finfo.time_write, 134_000_000_000_000_002);
}
