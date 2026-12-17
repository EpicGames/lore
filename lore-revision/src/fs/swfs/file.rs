use std::ffi::CString;

use crate::fs::filesystem_provider::FileInfo;
use crate::fs::swfs::api_interface::SwfsInterfaceError;
use crate::fs::swfs::api_interface::swfs_api::SWFSFInfo;
use crate::fs::swfs::api_interface::swfs_api::SWFSFile;
use crate::fs::swfs::api_interface::swfs_api::swfs_u32;
use crate::fs::swfs::api_interface::swfs_api::swfs_u64;

/// `FILE_ATTRIBUTE_DIRECTORY`, set in an `SWFSFile`'s attributes for a directory.
pub const DIRECTORY_ATTRIBUTE: swfs_u64 = 0x10;

pub struct SwfsFileArray {
    files: Box<[SwfsFile]>,
}

impl SwfsFileArray {
    pub fn empty() -> Self {
        Self::new(Vec::new())
    }

    pub fn new(files: Vec<SwfsFile>) -> Self {
        let mut this = SwfsFileArray {
            files: files.into_boxed_slice(),
        };
        for i in 1..this.files.len() {
            let next_ptr = std::ptr::from_mut(&mut this.files[i].file);
            this.files[i - 1].file.next = next_ptr;
        }
        this
    }

    /// Each entry's name, whether it is a directory, and its size, for a test of a listing.
    #[cfg(feature = "test-util")]
    pub fn entries(&self) -> Vec<(String, bool, u64)> {
        self.files
            .iter()
            .map(|file| {
                let name = unsafe { std::ffi::CStr::from_ptr(file.file.path) }
                    .to_string_lossy()
                    .into_owned();
                (
                    name,
                    file.file.finfo.attrs & DIRECTORY_ATTRIBUTE != 0,
                    file.file.finfo.size,
                )
            })
            .collect()
    }

    /// Whether the array names nothing.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn array_ptr(&self) -> *const SWFSFile {
        if self.files.is_empty() {
            std::ptr::null()
        } else {
            self.files.as_ptr().cast()
        }
    }
}

impl std::fmt::Debug for SwfsFileArray {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SwfsFileArray({} files)", self.files.len())
    }
}

/// Binary equivalent wrapper of an `SWFSFile` that owns the memory for the file name.
#[repr(C)]
pub struct SwfsFile {
    file: SWFSFile,
}

unsafe impl Send for SwfsFile {}

impl Drop for SwfsFile {
    fn drop(&mut self) {
        unsafe {
            drop(CString::from_raw(self.file.path));
        }
    }
}

impl SwfsFile {
    pub fn new(
        name: CString,
        file_info: &FileInfo,
        flags: Option<swfs_u32>,
    ) -> Result<SwfsFile, SwfsInterfaceError> {
        let name = name.into_raw();
        Ok(Self {
            file: SWFSFile {
                path: name,
                finfo: SWFSFInfo {
                    // SWFS gives a time to what the client gives none: the time of the thaw
                    // that names it, or of the last thaw for what is first listed later. A file
                    // that is to keep the time SWFS reported for it is given it with
                    // `set_times`.
                    time_create: 0,
                    time_write: 0,
                    size: file_info.size(),
                    attrs: if file_info.is_dir() {
                        DIRECTORY_ATTRIBUTE
                    } else {
                        0
                    },
                },
                file_index: 0,
                mod_flags: flags.unwrap_or(0),
                next: std::ptr::null_mut(),
                // SWFS ignores it in the entries a client hands in.
                source_path: std::ptr::null_mut(),
            },
        })
    }

    pub fn file(&self) -> &SWFSFile {
        &self.file
    }

    /// The path the entry names, as it is handed to SWFS.
    pub fn path(&self) -> &std::ffi::CStr {
        // SAFETY: the entry owns its NUL-terminated path until it is dropped.
        unsafe { std::ffi::CStr::from_ptr(self.file.path) }
    }

    /// Gives the entry the create and write times SWFS itself reported for the file, in its
    /// units, so SWFS keeps them rather than giving the file the time of the thaw. SWFS takes a
    /// time from an entry of a directory listing: for a file that is there already it ignores
    /// the one in a thaw's entry.
    pub fn set_times(&mut self, created: swfs_u64, written: swfs_u64) {
        self.file.finfo.time_create = created;
        self.file.finfo.time_write = written;
    }
}
