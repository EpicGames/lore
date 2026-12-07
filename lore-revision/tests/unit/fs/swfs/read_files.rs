// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! What a mount answers a batch of reads from SWFS (`read_files`) with, over a revision and no
//! mount.

use std::ffi::CString;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use lore_base::test_util::TempDir;
use lore_revision::fs::swfs::api_interface::SwfsInterface;
use lore_revision::fs::swfs::api_interface::answer_each;
use lore_revision::fs::swfs::api_interface::swfs_api::SWFSFile;
use lore_revision::fs::swfs::api_interface::swfs_api::SWFSReadRequest;
use lore_revision::fs::swfs::mount_resources::MountResources;
use lore_revision::fs::swfs::mount_resources::SwfsExecutionToken;
use lore_revision::fs::swfs::paths::MountPath;

use super::listing_fixture::Held;
use super::listing_fixture::in_context;
use super::listing_fixture::revision_state;
use super::listing_fixture::test_repository;

/// A request to read `length` bytes at `offset` of `file` into `buffer`, which SWFS has not
/// answered: its count of bytes read is one no read gives.
fn request(file: &mut SWFSFile, buffer: &mut [u8], offset: u64, length: usize) -> SWFSReadRequest {
    assert!(length <= buffer.len());
    SWFSReadRequest {
        file,
        out_buffer: buffer.as_mut_ptr().cast(),
        read_offset: offset,
        num_bytes_to_read: length as u64,
        num_bytes_read: u64::MAX,
    }
}

/// An `SWFSFile` naming `path`, as SWFS hands one to a read, with nothing known of the file.
fn swfs_file(path: &CString) -> SWFSFile {
    // SAFETY: an `SWFSFile` is integers and pointers, for which zero is a value.
    let mut file: SWFSFile = unsafe { std::mem::zeroed() };
    file.path = path.as_ptr().cast_mut();
    file
}

#[tokio::test]
async fn a_batch_past_the_limit_keeps_its_answers_in_flight_within_it() {
    const LIMIT: usize = 4;
    let path = CString::new("\\file.txt").expect("a path");
    let mut file = swfs_file(&path);
    let mut buffer = [0u8; 1];
    let mut requests: Vec<SWFSReadRequest> = (0..LIMIT as u64 * 5)
        .map(|offset| request(&mut file, &mut buffer, offset, 1))
        .collect();
    let in_flight = AtomicUsize::new(0);
    let most_in_flight = AtomicUsize::new(0);

    answer_each(&mut requests, LIMIT, |request| {
        let offset = request.read_offset;
        let (in_flight, most_in_flight) = (&in_flight, &most_in_flight);
        async move {
            let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            most_in_flight.fetch_max(now, Ordering::SeqCst);
            // Yields so the other answers of the batch start while this one is in flight.
            tokio::task::yield_now().await;
            in_flight.fetch_sub(1, Ordering::SeqCst);
            offset + 100
        }
    })
    .await;

    assert_eq!(most_in_flight.load(Ordering::SeqCst), LIMIT);
    let answered: Vec<u64> = requests
        .iter()
        .map(|request| request.num_bytes_read)
        .collect();
    let expected: Vec<u64> = (0..LIMIT as u64 * 5).map(|offset| offset + 100).collect();
    assert_eq!(answered, expected);
}

#[tokio::test]
async fn a_batch_is_answered_request_by_request_as_single_reads_are() {
    const FIRST: &[u8] = b"the first file";
    const SECOND: &[u8] = b"second";
    // Boxed: the test holds the mount's resources and four read buffers across its awaits.
    Box::pin(in_context(async {
        let mount = TempDir::new("swfs-read-files");
        let repository = test_repository().await;
        let state = revision_state(
            &repository,
            &[
                ("dir/first.txt", Held::File(FIRST)),
                ("dir/second.txt", Held::File(SECOND)),
            ],
        )
        .await;
        let mount_path = MountPath::new(&mount.path().join("mount")).expect("a mount path");
        let resources = MountResources::for_test(repository, Some(state), mount_path).await;
        let reads_before = resources.callbacks().mark();
        let interface = SwfsInterface::unmounted(resources);

        let first_path = CString::new("\\dir\\first.txt").expect("a path");
        let second_path = CString::new("\\dir\\second.txt").expect("a path");
        let missing_path = CString::new("\\dir\\missing.txt").expect("a path");
        let mut first = swfs_file(&first_path);
        let mut second = swfs_file(&second_path);
        let mut missing = swfs_file(&missing_path);
        // More than a file holds is asked for, as SWFS asks by the buffer it has.
        let mut whole_first = [0u8; 64];
        let mut tail_of_first = [0u8; 64];
        let mut whole_second = [0u8; 64];
        let mut of_missing = [0u8; 64];
        let mut requests = [
            request(&mut first, &mut whole_first, 0, 64),
            request(&mut second, &mut whole_second, 0, 64),
            request(&mut missing, &mut of_missing, 0, 64),
            // A second read of a file the batch already names, through the same `SWFSFile`.
            request(&mut first, &mut tail_of_first, 4, 5),
        ];

        interface
            .answer_reads(SwfsExecutionToken::for_test(), &mut requests)
            .await;

        let read: Vec<u64> = requests
            .iter()
            .map(|request| request.num_bytes_read)
            .collect();
        assert_eq!(read, [FIRST.len() as u64, SECOND.len() as u64, 0, 5]);
        assert_eq!(&whole_first[..FIRST.len()], FIRST);
        assert_eq!(&whole_second[..SECOND.len()], SECOND);
        assert_eq!(&tail_of_first[..5], &FIRST[4..9]);
        assert_eq!(first.finfo.size, FIRST.len() as u64);
        assert_eq!(second.finfo.size, SECOND.len() as u64);
        assert_eq!(
            interface
                .resources()
                .callbacks()
                .since(reads_before)
                .read_file,
            4,
            "each request of a batch counts as a read"
        );
        assert_eq!(interface.resources().callbacks().read_batches(), 1);
    }))
    .await;
}
