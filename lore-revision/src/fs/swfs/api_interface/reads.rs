//! Answers to the reads SWFS asks for through its `read_file` and `read_files` callbacks.

use std::ffi::CStr;
use std::ffi::c_void;
use std::ptr::slice_from_raw_parts_mut;

use futures::StreamExt;

use super::SwfsInterface;
use super::swfs_api::SWFSFile;
use super::swfs_api::SWFSReadFlag_MovedSource;
use super::swfs_api::SWFSReadRequest;
use super::swfs_api::swfs_u64;
use crate::fs::swfs::mount_resources::SwfsExecutionToken;
use crate::fs::swfs::paths::SwfsPath;

/// Reads of one `read_files` batch in flight at once. SWFS sets no limit on a batch.
const BATCH_READS_IN_FLIGHT: usize = 32;

/// Sets the `num_bytes_read` of each of `requests` to what `answer` answers for it, with at most
/// `in_flight` of the answers in flight at once.
#[lore_macro::test_pub]
async fn answer_each<F: Future<Output = swfs_u64>>(
    requests: &mut [SWFSReadRequest],
    in_flight: usize,
    answer: impl Fn(&SWFSReadRequest) -> F,
) {
    let answer = &answer;
    futures::stream::iter(requests)
        .for_each_concurrent(in_flight, |request| async move {
            request.num_bytes_read = answer(request).await;
        })
        .await;
}

impl SwfsInterface {
    /// Answers each of `requests` as [`Self::answer_read`] answers one read, up to
    /// [`BATCH_READS_IN_FLIGHT`] at a time, so the remote is asked together for the files the
    /// store lacks. On a callback's thread the reads the store answers run one after another,
    /// as every file operation of that thread does
    /// ([`MountResources::run_in_runtime_with_context`]).
    ///
    /// [`MountResources::run_in_runtime_with_context`]: crate::fs::swfs::mount_resources::MountResources::run_in_runtime_with_context
    #[lore_macro::test_pub]
    pub(super) async fn answer_reads(
        &self,
        token: SwfsExecutionToken,
        requests: &mut [SWFSReadRequest],
    ) {
        self.resources.callbacks().record_read_batch();
        answer_each(requests, BATCH_READS_IN_FLIGHT, |request| {
            self.answer_read(
                token,
                request.file,
                request.out_buffer,
                request.read_offset,
                request.num_bytes_to_read,
            )
        })
        .await;
    }

    /// Reads `num_bytes_to_read` bytes at `read_offset` of `file` into `out_buffer`, sets the
    /// size and times of `file` to those of the file read, and answers how many bytes it read:
    /// 0 for a read that failed, which is logged. The read is answered from what the mount
    /// describes to SWFS ([`MountResources::read_file_as_described`]), which is what SWFS holds
    /// the file as: for a file SWFS says the user moved (`SWFSReadFlag_MovedSource`), what the
    /// mount described before the thaw being asked for
    /// ([`MountResources::read_moved_file_as_described`]).
    ///
    /// [`MountResources::read_file_as_described`]: crate::fs::swfs::mount_resources::MountResources::read_file_as_described
    /// [`MountResources::read_moved_file_as_described`]: crate::fs::swfs::mount_resources::MountResources::read_moved_file_as_described
    ///
    /// `file` is borrowed only between awaits, as two reads of one batch may name the same
    /// `SWFSFile`.
    pub(super) async fn answer_read(
        &self,
        token: SwfsExecutionToken,
        file: *mut SWFSFile,
        out_buffer: *mut c_void,
        read_offset: swfs_u64,
        num_bytes_to_read: swfs_u64,
    ) -> swfs_u64 {
        self.resources.callbacks().record_read_file();
        let file_name = unsafe { CStr::from_ptr((*file).path) }
            .to_string_lossy()
            .into_owned();
        let moved = unsafe { (*file).mod_flags } & SWFSReadFlag_MovedSource != 0;
        let out_buffer = unsafe {
            &mut *slice_from_raw_parts_mut(out_buffer.cast::<u8>(), num_bytes_to_read as usize)
        };
        let range = read_offset as usize..(read_offset + num_bytes_to_read) as usize;
        let path = SwfsPath(&file_name);
        let read = if moved {
            self.resources
                .read_moved_file_as_described(token, path, range, out_buffer)
                .await
        } else {
            self.resources
                .read_file_as_described(token, path, range, out_buffer)
                .await
        };
        let (read_count, file_info) = match read {
            Ok(read) => read,
            Err(error) => {
                Self::handle_lore_error(error);
                return 0;
            }
        };
        let file = unsafe { &mut *file };
        // No time is given, as in every entry Lore hands SWFS, so SWFS keeps the one it gave.
        file.finfo.time_create = 0;
        file.finfo.time_write = 0;
        file.finfo.size = file_info.size();
        file.finfo.attrs = 0;
        read_count as swfs_u64
    }
}
