// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::ops::Range;

use bytes::Bytes;
use lore_io::IoFile;
use lore_storage::Address;
use lore_storage::Context;
use lore_storage::FlushOptions;
use lore_storage::Fragment;
use lore_storage::FragmentReference;
use lore_storage::Hash;
use lore_storage::Partition;
use lore_storage::concurrency::FRAGMENT_MINIMUM_COST_KIB;
use lore_storage::concurrency::fragment_limiter;
use lore_storage::concurrency::fragment_permit_count;
use lore_storage::defragment::*;
use lore_storage::error::StorageError;
use lore_storage::fragment_flags::FragmentFlags;
use lore_storage::immutable_store::CopyBehavior;
use lore_storage::immutable_store::ImmutableStore;
use tokio::sync::Semaphore;
use tokio::sync::mpsc::Sender;
use tokio::sync::mpsc::channel;

mod walk_leaf_level {
    use super::*;

    /// Hashes are distinct and non-zero: a zero hash is a hole, which the walk sends on
    /// whatever its size, so a list built from `Hash::default()` would not reach the size
    /// checks these tests are about.
    fn refs(offsets: &[u64]) -> Vec<FragmentReference> {
        offsets
            .iter()
            .map(|&o| FragmentReference {
                hash: lore_storage::hash::hash_slice(&o.to_le_bytes()),
                offset_content: o,
            })
            .collect()
    }

    /// Drive `walk_leaf_level` over the whole level and collect emitted leaves.
    async fn run(
        fragment_list: &[FragmentReference],
        total_content_size: usize,
        base_offset: u64,
    ) -> Result<Vec<LeafReference>, StorageError> {
        // Saturating: the overflow cases below hand this a base that cannot legally be
        // added to, and it is the walker's job to say so rather than the harness's.
        run_windowed(
            fragment_list,
            total_content_size,
            base_offset,
            base_offset..base_offset.saturating_add(total_content_size as u64),
        )
        .await
    }

    /// Drive `walk_leaf_level` over `window` and collect emitted leaves.
    async fn run_windowed(
        fragment_list: &[FragmentReference],
        total_content_size: usize,
        base_offset: u64,
        window: Range<u64>,
    ) -> Result<Vec<LeafReference>, StorageError> {
        let (tx, mut rx) = channel::<LeafReference>(32);
        let context = Context::default();
        let walk_result = walk_leaf_level(
            fragment_list,
            total_content_size,
            base_offset,
            &window,
            context,
            &tx,
        )
        .await;
        drop(tx);
        let mut leaves = Vec::new();
        while let Some(leaf) = rx.recv().await {
            leaves.push(leaf);
        }
        walk_result.map(|()| leaves)
    }

    #[tokio::test]
    async fn accepts_well_formed_list() {
        // Base 0, content 2000, refs at 0 / 500 / 1500.
        // Chunks: 500, 1000, 500 (final = 2000 - 1500).
        let list = refs(&[0, 500, 1500]);
        let leaves = run(&list, 2000, 0).await.expect("well-formed");
        assert_eq!(leaves.len(), 3);
        assert_eq!(leaves[0].expected_size, 500);
        assert_eq!(leaves[1].expected_size, 1000);
        assert_eq!(leaves[2].expected_size, 500);
    }

    #[tokio::test]
    async fn accepts_interior_list_with_nonzero_base_offset() {
        // Child list for a sublist that lives between absolute offsets
        // 10_000 and 12_000. Refs are in the absolute coordinate system.
        let list = refs(&[10_000, 10_500, 11_000]);
        let leaves = run(&list, 2000, 10_000).await.expect("interior ok");
        assert_eq!(leaves.len(), 3);
        assert_eq!(leaves[0].expected_size, 500);
        assert_eq!(leaves[1].expected_size, 500);
        assert_eq!(leaves[2].expected_size, 1000); // 10_000 + 2000 - 11_000
    }

    #[tokio::test]
    async fn rejects_non_increasing_offsets() {
        // Second offset equal to first — checked_sub gives zero after the
        // strict-increasing invariant would normally have rejected it;
        // here the zero-size branch catches it instead. Either way:
        // rejected.
        let list = refs(&[100, 100, 500]);
        run(&list, 1000, 0).await.expect_err("non-increasing");
    }

    #[tokio::test]
    async fn rejects_decreasing_offsets() {
        let list = refs(&[500, 100]);
        run(&list, 1000, 0).await.expect_err("decreasing");
    }

    #[tokio::test]
    async fn rejects_base_plus_content_overflow() {
        // base_offset near u64::MAX + a non-trivial content size wraps.
        let list = refs(&[u64::MAX - 10]);
        run(&list, 100, u64::MAX - 10)
            .await
            .expect_err("overflow on base+content");
    }

    #[tokio::test]
    async fn rejects_last_offset_at_or_past_content_end() {
        // base=0, content=1000, ref at 1000 → final chunk would be 0 bytes.
        let list = refs(&[0, 1000]);
        run(&list, 1000, 0).await.expect_err("last at end");
    }

    #[tokio::test]
    async fn rejects_chunk_exceeding_threshold() {
        // Two refs spanning 1 MiB of content inside a 2 MiB window — the
        // first chunk is 1 MiB, exceeding FRAGMENT_SIZE_THRESHOLD (256 KiB).
        // A hostile peer's intermediate list that somehow looks like a leaf
        // list with oversized chunks is rejected here.
        let span = lore_storage::FRAGMENT_SIZE_THRESHOLD + 1;
        let list = refs(&[0, span as u64]);
        run(&list, span * 2, 0).await.expect_err("oversized chunk");
    }

    #[tokio::test]
    async fn accepts_single_ref_list() {
        // Single leaf with the whole content window. Not produced by the
        // engine (lists have ≥ 2 refs by construction), but walk_leaf_level
        // itself doesn't enforce that — the ≥ 2 check lives in
        // validate_fragment_list on the Put side.
        let list = refs(&[0]);
        let leaves = run(&list, 500, 0).await.expect("single ref ok");
        assert_eq!(leaves.len(), 1);
        assert_eq!(leaves[0].expected_size, 500);
    }

    /// A window inside one leaf yields that leaf alone, clipped to the window and
    /// positioned at the start of the output. The leaf's own size is unchanged: the
    /// payload is verified whole, and only what is delivered is narrowed.
    #[tokio::test]
    async fn a_window_inside_one_leaf_yields_only_that_leaf() {
        let list = refs(&[0, 500, 1500]);
        let leaves = run_windowed(&list, 2000, 0, 600..700)
            .await
            .expect("windowed");
        assert_eq!(leaves.len(), 1);
        assert_eq!(leaves[0].expected_size, 1000);
        assert_eq!(leaves[0].clip, 100..200);
        assert_eq!(leaves[0].target_offset, 0);
    }

    /// A window spanning three leaves clips only the ends. Targets tile the output from
    /// zero, which is what makes the file sink's coverage check add up for a range.
    #[tokio::test]
    async fn a_window_spanning_leaves_clips_only_the_ends() {
        let list = refs(&[0, 500, 1500]);
        let leaves = run_windowed(&list, 2000, 0, 400..1600)
            .await
            .expect("windowed");
        assert_eq!(leaves.len(), 3);
        assert_eq!(
            (leaves[0].clip.clone(), leaves[0].target_offset),
            (400..500, 0)
        );
        assert_eq!(
            (leaves[1].clip.clone(), leaves[1].target_offset),
            (0..1000, 100)
        );
        assert_eq!(
            (leaves[2].clip.clone(), leaves[2].target_offset),
            (0..100, 1100)
        );

        let delivered: u64 = leaves
            .iter()
            .map(|leaf| leaf.clip.end - leaf.clip.start)
            .sum();
        assert_eq!(delivered, 1200, "the clips must cover the window exactly");
    }

    /// A window touching no entry yields nothing while still checking the list: a
    /// malformed list is malformed whichever part of the content a caller asks for.
    #[tokio::test]
    async fn a_window_past_the_level_yields_nothing() {
        let list = refs(&[0, 500, 1500]);
        let leaves = run_windowed(&list, 2000, 0, 2000..2500)
            .await
            .expect("past the end is empty, not an error");
        assert!(leaves.is_empty());

        let bad = refs(&[0, 1000, 500]);
        run_windowed(&bad, 2000, 0, 2000..2500)
            .await
            .expect_err("a list outside the window is still validated");
    }

    /// Interior levels carry absolute offsets, so a window has to be compared in the
    /// same coordinates rather than rebased per level.
    #[tokio::test]
    async fn a_window_on_an_interior_level_uses_absolute_offsets() {
        let list = refs(&[10_000, 10_500, 11_000]);
        let leaves = run_windowed(&list, 2000, 10_000, 10_400..10_600)
            .await
            .expect("interior windowed");
        assert_eq!(leaves.len(), 2);
        assert_eq!(
            (leaves[0].clip.clone(), leaves[0].target_offset),
            (400..500, 0)
        );
        assert_eq!(
            (leaves[1].clip.clone(), leaves[1].target_offset),
            (0..100, 100)
        );
    }
}

mod write_to_file {
    //! Direct unit tests for the file write sink's runtime bounds check.
    //!
    //! In the full pipeline the leaf contiguity check in `fetch_unordered`
    //! filters out the inputs that would make this bound fire, so these
    //! tests exercise the sink in isolation — the bound is defense-in-depth
    //! against any future producer that bypasses earlier validation. Unlike
    //! the memory-mapped sink this replaced, an unchecked offset here is not
    //! unsound, but it would still write far past the intended end of file.
    use lore_base::test_util::TempDir;

    use super::*;

    const SIZE: usize = 100;

    /// A sized target file, opened the way the materialization path opens one.
    async fn target(dir: &TempDir, name: &str) -> IoFile {
        lore_storage::defragment::open_file_write(dir.path().join(name), SIZE, false, false)
            .await
            .expect("create target file")
            .0
    }

    /// Send one message carrying a permit, as the fetch pool does.
    async fn send_one(tx: &DataSender, offset: usize, payload: Bytes) {
        let permit = fragment_limiter()
            .acquire_many(fragment_permit_count(payload.len()))
            .await
            .expect("permit");
        tx.send(DataMessage::Payload(offset, payload, permit))
            .await
            .expect("send");
    }

    /// Send one range the file already holds, as the fetch pool does for a leaf it checked there.
    async fn send_held(tx: &DataSender, offset: usize, len: usize) {
        tx.send(DataMessage::Held(offset, len as u64))
            .await
            .expect("send");
    }

    /// A held range counts toward the file as written, and its bytes are left as they are.
    #[tokio::test]
    async fn counts_a_held_range_as_written_and_leaves_its_bytes() {
        let dir = TempDir::new("lore-storage-sink-test-");
        let file = target(&dir, "held").await;
        file.write_all_at(Bytes::from(vec![0x5A; 20]), 10)
            .await
            .expect("write the held range");
        let (tx, rx) = channel::<DataMessage>(4);
        send_one(&tx, 0, Bytes::from(vec![0xCD; 10])).await;
        send_held(&tx, 10, 20).await;
        send_one(&tx, 30, Bytes::from(vec![0xEF; SIZE - 30])).await;
        drop(tx);

        lore_storage::defragment::write_to_file(file.clone(), SIZE, rx)
            .await
            .expect("a file covered by written and held ranges");

        let contents = file.read_exact_at(SIZE, 0).await.expect("read back");
        assert_eq!(&contents[10..30], &[0x5A; 20]);
    }

    #[tokio::test]
    async fn rejects_a_held_range_past_end() {
        let dir = TempDir::new("lore-storage-sink-test-");
        let file = target(&dir, "held-past-end").await;
        let (tx, rx) = channel::<DataMessage>(4);
        send_held(&tx, 95, 10).await;
        drop(tx);

        let err = lore_storage::defragment::write_to_file(file, SIZE, rx)
            .await
            .expect_err("a held range past the end should be rejected");
        assert!(
            err.to_string().contains("out of bounds"),
            "unexpected error: {err}"
        );
    }

    /// Held and written ranges that do not add up to the file leave a hole, as written ranges
    /// alone do.
    #[tokio::test]
    async fn rejects_held_and_written_ranges_that_do_not_cover_the_file() {
        let dir = TempDir::new("lore-storage-sink-test-");
        let file = target(&dir, "held-hole").await;
        let (tx, rx) = channel::<DataMessage>(4);
        send_one(&tx, 0, Bytes::from(vec![0xAB; 20])).await;
        send_held(&tx, 40, SIZE - 40).await;
        drop(tx);

        let err = lore_storage::defragment::write_to_file(file, SIZE, rx)
            .await
            .expect_err("a hole should be rejected");
        assert!(
            err.to_string().contains("covers 80 of 100 bytes"),
            "unexpected error: {err}"
        );
    }

    /// A hole counts toward the file, and reads as zeros where the target held content
    /// before: a file written in place, or one an earlier write left behind.
    #[tokio::test]
    async fn a_hole_reads_as_zeros_in_a_target_that_held_content() {
        let dir = TempDir::new("lore-storage-sink-test-");
        let path = dir.path().join("reused");
        std::fs::write(&path, vec![0xEE; SIZE]).expect("write the earlier content");
        let (file, _) = lore_storage::defragment::open_file_write(&path, SIZE, false, false)
            .await
            .expect("open the target");
        let (tx, rx) = channel::<DataMessage>(4);
        send_one(&tx, 0, Bytes::from(vec![0xAB; 30])).await;
        tx.send(DataMessage::Hole(30, 50)).await.expect("send");
        send_one(&tx, 80, Bytes::from(vec![0xCD; SIZE - 80])).await;
        drop(tx);

        lore_storage::defragment::write_to_file(file.clone(), SIZE, rx)
            .await
            .expect("a hole covers its range");

        let contents = file.read_exact_at(SIZE, 0).await.expect("read back");
        assert_eq!(&contents[..30], &[0xAB; 30]);
        assert_eq!(&contents[30..80], &[0; 50]);
        assert_eq!(&contents[80..], &[0xCD; SIZE - 80]);
    }

    #[tokio::test]
    async fn accepts_in_bounds_write() {
        let dir = TempDir::new("lore-storage-sink-test-");
        let file = target(&dir, "in-bounds").await;
        let (tx, rx) = channel::<DataMessage>(4);
        send_one(&tx, 0, Bytes::from(vec![0xCD; 10])).await;
        send_one(&tx, 10, Bytes::from(vec![0xAB; 20])).await;
        send_one(&tx, 30, Bytes::from(vec![0xEF; SIZE - 30])).await;
        drop(tx);

        lore_storage::defragment::write_to_file(file.clone(), SIZE, rx)
            .await
            .expect("in-bounds write");

        let contents = file.read_exact_at(SIZE, 0).await.expect("read back");
        assert_eq!(&contents[10..30], &[0xAB; 20]);
    }

    /// Payloads that stay in bounds but do not add up to the file: the target is
    /// `set_len` up front, so the uncovered range is zeros in a file that would
    /// otherwise be renamed into place as complete.
    #[tokio::test]
    async fn rejects_payloads_that_do_not_cover_the_file() {
        let dir = TempDir::new("lore-storage-sink-test-");
        let file = target(&dir, "hole").await;
        let (tx, rx) = channel::<DataMessage>(4);
        send_one(&tx, 0, Bytes::from(vec![0xAB; 20])).await;
        send_one(&tx, 40, Bytes::from(vec![0xAB; SIZE - 40])).await;
        drop(tx);

        let err = lore_storage::defragment::write_to_file(file, SIZE, rx)
            .await
            .expect_err("a hole should be rejected");
        assert!(
            err.to_string().contains("covers 80 of 100 bytes"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn rejects_offset_plus_length_past_end() {
        let dir = TempDir::new("lore-storage-sink-test-");
        let file = target(&dir, "past-end").await;
        let (tx, rx) = channel::<DataMessage>(4);
        send_one(&tx, 95, Bytes::from(vec![0u8; 10])).await; // 95 + 10 > 100
        drop(tx);

        let err = lore_storage::defragment::write_to_file(file, SIZE, rx)
            .await
            .expect_err("OOB should be rejected");
        assert!(
            err.to_string().contains("out of bounds"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn rejects_offset_at_exact_end_with_nonzero_length() {
        let dir = TempDir::new("lore-storage-sink-test-");
        let file = target(&dir, "exact-end").await;
        let (tx, rx) = channel::<DataMessage>(4);
        send_one(&tx, SIZE, Bytes::from(vec![0u8; 1])).await;
        drop(tx);

        lore_storage::defragment::write_to_file(file, SIZE, rx)
            .await
            .expect_err("offset==size with data should be rejected");
    }

    #[tokio::test]
    async fn rejects_arithmetic_overflow() {
        let dir = TempDir::new("lore-storage-sink-test-");
        let file = target(&dir, "overflow").await;
        let (tx, rx) = channel::<DataMessage>(4);
        send_one(&tx, usize::MAX - 5, Bytes::from(vec![0u8; 10])).await;
        drop(tx);

        let err = lore_storage::defragment::write_to_file(file, SIZE, rx)
            .await
            .expect_err("offset + len overflow rejected");
        assert!(
            err.to_string().contains("overflow"),
            "unexpected error: {err}"
        );
    }
}

/// A file opened for an unbuffered write is unbuffered on Windows only.
#[tokio::test]
async fn an_unbuffered_open_is_unbuffered_on_windows_only() {
    let dir = lore_base::test_util::TempDir::new("lore-storage-unbuffered-open-");
    let (_file, unbuffered) = open_file_write(dir.path().join("file"), 100, false, true)
        .await
        .expect("open the file");
    assert_eq!(unbuffered, cfg!(target_family = "windows"));
}

#[cfg(target_family = "windows")]
mod write_unbuffered {
    use std::path::Path;

    use lore_base::test_util::TempDir;
    use lore_io::unbuffered::test_util::Refusal;
    use lore_io::unbuffered::test_util::refuse_unbuffered;

    use super::*;

    const SECTOR: u64 = lore_io::UNBUFFERED_ALIGNMENT as u64;

    /// A deterministic stream of numbers, so a failing case repeats.
    struct Numbers(u64);

    impl Numbers {
        fn below(&mut self, bound: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % bound
        }
    }

    /// `size` bytes of content that differ from byte to byte.
    fn content(size: u64) -> Vec<u8> {
        (0..size).map(|i| (i * 31 % 251) as u8).collect()
    }

    /// `size` bytes cut into pieces at points `numbers` picks, short ones among them, each a hole
    /// with chance 1 in `hole_in`, in an order `numbers` picks: offset, length, and whether a hole.
    fn pieces(numbers: &mut Numbers, size: u64, hole_in: u64) -> Vec<(u64, u64, bool)> {
        let mut pieces = Vec::new();
        let mut offset = 0;
        while offset < size {
            let len = match numbers.below(4) {
                0 => 1 + numbers.below(3 * SECTOR / 2),
                _ => 1 + numbers.below(40_000),
            }
            .min(size - offset);
            pieces.push((offset, len, numbers.below(hole_in) == 0));
            offset += len;
        }
        for i in (1..pieces.len()).rev() {
            pieces.swap(i, numbers.below(i as u64 + 1) as usize);
        }
        pieces
    }

    /// Lands `write` on `disk` as an unbuffered write lands: at its offset, its parts, then zeros to
    /// the end of the sector. Counts each sector it writes in `writes_of`.
    fn land(disk: &mut Vec<u8>, writes_of: &mut [u32], size: u64, write: &SectorWrite) {
        assert!(
            write.offset.is_multiple_of(SECTOR),
            "a write starts on a sector"
        );
        let len: u64 = write.parts.0.iter().map(|part| part.len() as u64).sum();
        let end = write.offset + len;
        assert!(
            end.is_multiple_of(SECTOR) || end == size,
            "a write ends on a sector or at the end of the file"
        );
        let padded = end.next_multiple_of(SECTOR) as usize;
        if disk.len() < padded {
            disk.resize(padded, 0);
        }
        let mut at = write.offset as usize;
        for part in &write.parts.0 {
            disk[at..at + part.len()].copy_from_slice(part);
            at += part.len();
        }
        disk[at..padded].fill(0);
        for sector in write.offset / SECTOR..end.div_ceil(SECTOR) {
            writes_of[sector as usize] += 1;
        }
    }

    /// Leaves and holes cut at any byte, short ones among them, taken in any order, are written in
    /// writes that start on a sector and end on one or at the end of the file: every sector that
    /// holds content once, no sector twice, and no piece left over.
    #[test]
    fn leaves_cut_anywhere_and_taken_in_any_order_write_each_sector_once() {
        let mut numbers = Numbers(7);
        for size in [1, 100, SECTOR, SECTOR + 1, 2 * SECTOR - 1, 70_000, 300_001] {
            let expected = content(size);
            for _ in 0..200 {
                let pieces = pieces(&mut numbers, size, 5);
                let mut sectors = PartialSectors::new(size);
                let mut disk = Vec::new();
                let mut writes_of = vec![0u32; size.div_ceil(SECTOR) as usize];
                let mut writes = Vec::new();
                for &(offset, len, hole) in &pieces {
                    let data = (!hole).then(|| {
                        Bytes::copy_from_slice(&expected[offset as usize..(offset + len) as usize])
                    });
                    sectors.take(offset, len, data, None, &mut writes);
                    for write in writes.drain(..) {
                        land(&mut disk, &mut writes_of, size, &write);
                    }
                }
                assert!(sectors.is_empty(), "every partial sector is completed");
                disk.resize(size.next_multiple_of(SECTOR) as usize, 0);
                assert_eq!(
                    &disk[..size as usize],
                    &with_holes(&expected, &pieces)[..],
                    "size {size}"
                );
                for (sector, writes) in writes_of.iter().enumerate() {
                    let start = sector as u64 * SECTOR;
                    let holds_data = pieces.iter().any(|&(offset, len, hole)| {
                        !hole && offset < start + SECTOR && offset + len > start
                    });
                    assert!(
                        *writes <= 1,
                        "sector {sector} of {size} written {writes} times"
                    );
                    if holds_data {
                        assert_eq!(*writes, 1, "sector {sector} of {size} holds content");
                    }
                }
            }
        }
    }

    /// The part of a leaf kept in a sector it shares with a leaf that has not arrived holds none of
    /// the leaf's budget: all of it goes with the leaf's write, so kept pieces cannot hold the
    /// budget the leaves they wait for need to be fetched.
    #[tokio::test]
    async fn a_kept_sector_piece_holds_no_fragment_budget() {
        let budget: &'static Semaphore = Box::leak(Box::new(Semaphore::new(1024)));
        let size = 3 * SECTOR;
        let first = 5_000;
        let expected = content(size);
        let mut sectors = PartialSectors::new(size);
        let mut writes = Vec::new();
        let permit = budget
            .acquire_many(fragment_permit_count(first as usize))
            .await
            .expect("permit");
        sectors.take(
            0,
            first,
            Some(Bytes::copy_from_slice(&expected[..first as usize])),
            Some(permit),
            &mut writes,
        );
        assert_eq!(writes.len(), 1, "the first sector is written");
        assert_eq!(
            budget.available_permits(),
            1024 - fragment_permit_count(first as usize) as usize,
            "the leaf's write holds all its budget"
        );
        writes.clear();
        assert!(!sectors.is_empty(), "the leaf's tail is kept");
        assert_eq!(
            budget.available_permits(),
            1024,
            "the piece kept holds no budget"
        );

        let permit = budget
            .acquire_many(fragment_permit_count((size - first) as usize))
            .await
            .expect("permit");
        sectors.take(
            first,
            size - first,
            Some(Bytes::copy_from_slice(&expected[first as usize..])),
            Some(permit),
            &mut writes,
        );
        assert!(sectors.is_empty(), "the second leaf completes the sector");
        assert_eq!(writes.len(), 1, "one write of the rest of the file");
        assert_eq!(
            budget.available_permits(),
            1024 - fragment_permit_count((size - first) as usize) as usize,
            "the second leaf's write holds all its budget"
        );
        writes.clear();
        assert_eq!(budget.available_permits(), 1024, "all budget is released");

        let mut sectors = PartialSectors::new(size);
        let permit = budget
            .acquire_many(fragment_permit_count(100))
            .await
            .expect("permit");
        sectors.take(
            10,
            100,
            Some(Bytes::copy_from_slice(&expected[10..110])),
            Some(permit),
            &mut writes,
        );
        assert!(writes.is_empty(), "a leaf inside one sector makes no write");
        assert!(!sectors.is_empty(), "the leaf is kept");
        assert_eq!(
            budget.available_permits(),
            1024,
            "a leaf that makes no write releases its budget at once"
        );
    }

    /// A write of `len` bytes at `offset`, of one part and no budget.
    fn write_at(offset: u64, len: u64) -> SectorWrite {
        SectorWrite {
            offset,
            parts: WriteParts(smallvec::smallvec![Bytes::from(vec![0u8; len as usize])]),
            permits: smallvec::SmallVec::new(),
        }
    }

    /// The next write is the ready write of lowest offset, merged with the writes that continue it
    /// until a gap, or until one more would take it past the buffer a pool thread keeps.
    #[test]
    fn the_next_write_merges_a_contiguous_run_within_the_retained_buffer() {
        let cap = lore_io::PADDED_WRITE_RETAINED as u64;
        let mut ready = vec![
            write_at(3 * SECTOR, SECTOR),
            write_at(0, SECTOR),
            write_at(10 * SECTOR, SECTOR),
            write_at(SECTOR, 2 * SECTOR),
        ];
        let merged = next_write(&mut ready).expect("a write");
        assert_eq!(merged.offset, 0, "the lowest offset goes first");
        assert_eq!(merged.parts.0.len(), 3, "the run up to the gap is merged");
        let next = next_write(&mut ready).expect("a write");
        assert_eq!(next.offset, 10 * SECTOR, "the write past the gap goes next");
        assert!(next_write(&mut ready).is_none(), "nothing is left");

        let mut ready = vec![
            write_at(0, cap - SECTOR),
            write_at(cap - SECTOR, 2 * SECTOR),
        ];
        let first = next_write(&mut ready).expect("a write");
        assert_eq!(
            first.parts.0.len(),
            1,
            "a merge past the buffer is not made"
        );
        assert_eq!(ready.len(), 1, "the write that does not fit waits");
    }

    /// A target opened unbuffered, the way the materialization path opens one.
    async fn target(path: &Path, size: u64) -> IoFile {
        let (file, unbuffered) =
            lore_storage::defragment::open_file_write(path, size as usize, false, true)
                .await
                .expect("open the target");
        assert!(unbuffered, "the volume takes unbuffered writes");
        file
    }

    /// Delivers `pieces` of `content` to a sink writing `file` at `path`, as the fetch pool does,
    /// and answers what the sink returns.
    async fn deliver(
        file: IoFile,
        path: &Path,
        content: &[u8],
        pieces: &[(u64, u64, bool)],
    ) -> Result<(), StorageError> {
        let (tx, rx) = channel::<DataMessage>(PIPELINE_DATA_CHANNEL_SIZE);
        let sink = lore_base::lore_spawn!(lore_storage::defragment::write_unbuffered(
            file,
            path.to_path_buf(),
            content.len(),
            rx,
        ));
        for &(offset, len, hole) in pieces {
            let message = if hole {
                DataMessage::Hole(offset as usize, len)
            } else {
                let payload =
                    Bytes::copy_from_slice(&content[offset as usize..(offset + len) as usize]);
                let permit = fragment_limiter()
                    .acquire_many(fragment_permit_count(payload.len()))
                    .await
                    .expect("permit");
                DataMessage::Payload(offset as usize, payload, permit)
            };
            if tx.send(message).await.is_err() {
                break;
            }
        }
        drop(tx);
        sink.await.expect("the sink ends")
    }

    /// The content with the ranges of the holes among `pieces` zeroed.
    fn with_holes(content: &[u8], pieces: &[(u64, u64, bool)]) -> Vec<u8> {
        let mut want = content.to_vec();
        for &(offset, len, hole) in pieces {
            if hole {
                want[offset as usize..(offset + len) as usize].fill(0);
            }
        }
        want
    }

    /// A file written unbuffered holds its content and its exact length, whatever order its
    /// leaves and holes arrive in.
    #[tokio::test]
    async fn an_unbuffered_file_holds_its_content_whatever_order_its_leaves_arrive() {
        let dir = TempDir::new("lore-storage-unbuffered-");
        let size = 300_001;
        let content = content(size);
        let mut numbers = Numbers(11);
        for round in 0..4 {
            let pieces = pieces(&mut numbers, size, 7);
            let path = dir.path().join(format!("file-{round}"));
            deliver(target(&path, size).await, &path, &content, &pieces)
                .await
                .expect("the sink writes the file");
            assert_eq!(
                std::fs::read(&path).expect("read the file"),
                with_holes(&content, &pieces),
                "round {round}"
            );
        }
    }

    /// A file whose leaves fall short of its size fails rather than leaving zeros at its end.
    #[tokio::test]
    async fn an_unbuffered_file_short_of_its_content_fails() {
        let dir = TempDir::new("lore-storage-unbuffered-");
        let path = dir.path().join("short");
        let size = 3 * SECTOR + 10;
        let content = content(size);
        deliver(
            target(&path, size).await,
            &path,
            &content,
            &[(0, SECTOR + 7, false), (2 * SECTOR + 3, SECTOR, false)],
        )
        .await
        .expect_err("the content does not cover the file");
    }

    /// A leaf or a hole that reaches past the end of the file fails rather than growing it.
    #[tokio::test]
    async fn an_unbuffered_delivery_past_the_end_of_the_file_fails() {
        let dir = TempDir::new("lore-storage-unbuffered-bounds-");
        let size = 2 * SECTOR + 10;
        for (round, hole) in [false, true].into_iter().enumerate() {
            let path = dir.path().join(format!("file-{round}"));
            let (tx, rx) = channel::<DataMessage>(4);
            let sink = lore_base::lore_spawn!(lore_storage::defragment::write_unbuffered(
                target(&path, size).await,
                path.clone(),
                size as usize,
                rx,
            ));
            let past = SECTOR as usize..(size + 1) as usize;
            let message = if hole {
                DataMessage::Hole(past.start, past.len() as u64)
            } else {
                let permit = fragment_limiter()
                    .acquire_many(fragment_permit_count(past.len()))
                    .await
                    .expect("permit");
                DataMessage::Payload(
                    past.start,
                    Bytes::from(content(size + 1)).slice(past),
                    permit,
                )
            };
            tx.send(message).await.expect("send the delivery");
            drop(tx);
            sink.await
                .expect("the sink ends")
                .expect_err("the delivery reaches past the end of the file");
            assert_eq!(
                std::fs::metadata(&path).expect("stat the file").len(),
                size,
                "the file keeps its size"
            );
        }
    }

    /// A volume that refuses unbuffered writes has the file written through the file cache: the
    /// refused write, those after it and the partial sectors kept, counted as a fallback.
    #[tokio::test]
    async fn a_refused_unbuffered_write_has_the_file_written_through_the_file_cache() {
        let dir = TempDir::new("lore-storage-unbuffered-refused-write-");
        refuse_unbuffered(dir.path(), Refusal::Write);
        let size = 100_003;
        let content = content(size);
        let pieces = pieces(&mut Numbers(13), size, 6);
        let path = dir.path().join("file");
        let before = lore_io::unbuffered_fallbacks();
        deliver(target(&path, size).await, &path, &content, &pieces)
            .await
            .expect("the file is written through the file cache");
        assert_eq!(
            std::fs::read(&path).expect("read the file"),
            with_holes(&content, &pieces)
        );
        assert!(
            lore_io::unbuffered_fallbacks() > before,
            "the fallback is counted"
        );
    }

    /// A volume that refuses unbuffered opens has the file opened through the file cache, and so
    /// does a sparse write, whose holes an unbuffered write would not leave.
    #[tokio::test]
    async fn a_refused_or_sparse_unbuffered_open_opens_the_file_through_the_file_cache() {
        let dir = TempDir::new("lore-storage-unbuffered-refused-open-");
        let refused = dir.path().join("refused");
        std::fs::create_dir(&refused).expect("create the refused directory");
        refuse_unbuffered(&refused, Refusal::Open);
        let (_file, unbuffered) =
            lore_storage::defragment::open_file_write(refused.join("file"), 100, false, true)
                .await
                .expect("open through the file cache");
        assert!(!unbuffered, "a refused open is not unbuffered");
        let (_file, unbuffered) =
            lore_storage::defragment::open_file_write(dir.path().join("sparse"), 100, true, true)
                .await
                .expect("open sparse");
        assert!(!unbuffered, "a sparse file is not unbuffered");
    }
}

mod defragment_integration {
    //! End-to-end integration tests that wire a `LocalImmutableStore` with
    //! crafted fragment data and drive the read/defragment pipeline,
    //! covering checks that are only reachable through the full pipeline.
    use std::path::PathBuf;
    use std::sync::Arc;

    use lore_base::test_util::TempDir;
    use lore_storage::StoreError;
    use lore_storage::hash;
    use lore_storage::local::immutable_store::ImmutableStoreSettings;
    use lore_storage::local::immutable_store::LocalImmutableStore;
    use lore_storage::options::ReadOptions;
    use zerocopy::IntoBytes;

    use super::*;

    async fn make_store() -> (TempDir, Arc<dyn ImmutableStore>) {
        let dir = TempDir::new("lore-storage-defrag-test-");
        let store = LocalImmutableStore::new(
            Some(PathBuf::from(dir.as_ref())),
            ImmutableStoreSettings::default(),
        )
        .await
        .expect("create test store");
        (dir, store)
    }

    async fn put_leaf(
        store: &Arc<dyn ImmutableStore>,
        partition: Partition,
        context: Context,
        payload: Vec<u8>,
    ) -> (Address, Fragment) {
        let h = hash::hash_slice(&payload);
        let address = Address { hash: h, context };
        let fragment = Fragment {
            flags: 0,
            size_payload: payload.len() as u32,
            size_content: payload.len() as u64,
        };
        store
            .clone()
            .put(
                partition,
                address,
                fragment,
                Some(Bytes::from(payload)),
                false,
            )
            .await
            .expect("put leaf");
        (address, fragment)
    }

    /// Build a fragment list placing each address at the given content offset.
    fn refs_at(entries: &[(Address, u64)]) -> Vec<FragmentReference> {
        entries
            .iter()
            .map(|&(address, offset_content)| FragmentReference {
                hash: address.hash,
                offset_content,
            })
            .collect()
    }

    async fn put_list(
        store: &Arc<dyn ImmutableStore>,
        partition: Partition,
        context: Context,
        refs: &[FragmentReference],
        size_content: u64,
    ) -> Address {
        let refs_payload = Bytes::copy_from_slice(refs.as_bytes());
        let root_hash = hash::hash_slice(refs_payload.as_ref());
        let root_address = Address {
            hash: root_hash,
            context,
        };
        let root_fragment = Fragment {
            flags: FragmentFlags::PayloadFragmented.bits(),
            size_payload: refs_payload.len() as u32,
            size_content,
        };
        store
            .clone()
            .put(
                partition,
                root_address,
                root_fragment,
                Some(refs_payload),
                false,
            )
            .await
            .expect("put root list");
        root_address
    }

    /// Leaf A's offset delta claims 200 bytes but its actual payload is
    /// 100. The contiguity check at the fetch pool must reject this.
    /// Exercises the streaming defragment pipeline via `read_into_file`.
    #[tokio::test(flavor = "multi_thread")]
    async fn rejects_leaf_with_content_size_below_offset_delta() {
        let (dir, store) = make_store().await;
        let partition = Partition::from([0x01; 16]);
        let context = Context::from([0x01; 16]);

        let (leaf_a_addr, _) = put_leaf(&store, partition, context, vec![0xAA; 100]).await;
        let (leaf_b_addr, _) = put_leaf(&store, partition, context, vec![0xBB; 100]).await;

        // Root list: ref A at offset 0, ref B at offset 200.
        // Implies: leaf A = 200 bytes (actual 100), leaf B = 100 bytes
        // (actual 100, correct). size_content = 300 so last chunk = 100.
        let refs = [
            FragmentReference {
                hash: leaf_a_addr.hash,
                offset_content: 0,
            },
            FragmentReference {
                hash: leaf_b_addr.hash,
                offset_content: 200,
            },
        ];
        let root_address = put_list(&store, partition, context, &refs, 300).await;

        let out_path = dir.join("contiguity-fail.bin");
        let err = lore_storage::read::read_into_file(
            store.clone(),
            partition,
            root_address,
            &out_path,
            ".tmp",
            None,
            ReadOptions::default(),
            None,
        )
        .await
        .expect_err("should fail due to contiguity mismatch");

        assert!(
            err.to_string().contains("does not match expected"),
            "unexpected error: {err}"
        );
    }

    /// A consumer that stops reading is not a failure.
    ///
    /// `is_file_content_equal` streams a stored object and compares it with
    /// the file on disk, and stops at the first chunk that differs - which is
    /// the common case, since it only runs when the hashes already disagree.
    /// The pipeline behind it then has nowhere to send the chunks it has
    /// already fetched. That is not an error: there is none to deliver, since
    /// the consumer it would go to is the one that left, and none to log, for
    /// an operation that has done nothing wrong.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stream_whose_consumer_stops_reading_is_not_a_failure() {
        let (_dir, store) = make_store().await;
        let partition = Partition::from([0x0A; 16]);
        let context = Context::from([0x0A; 16]);

        // Enough leaves that the pipeline still has sends to make once the
        // consumer has taken its one chunk and gone.
        let mut refs = Vec::new();
        let mut offset = 0u64;
        for index in 0..16u8 {
            let (address, _) = put_leaf(&store, partition, context, vec![index; 1024]).await;
            refs.push(FragmentReference {
                hash: address.hash,
                offset_content: offset,
            });
            offset += 1024;
        }
        let root_address = put_list(&store, partition, context, &refs, offset).await;

        let options = ReadOptions::default().with_decompress();
        let (root_fragment, root_buffer) = lore_storage::read::load_fragment(
            store.clone(),
            partition,
            root_address,
            options,
            None,
        )
        .await
        .expect("load root list");

        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let pipeline = defragment_pipeline(
            store.clone(),
            partition,
            root_address,
            root_fragment,
            root_buffer,
            0..offset,
            DefragmentSink::Stream { sender },
            options,
            None,
            None,
        );
        let consumer = async move {
            receiver
                .recv()
                .await
                .expect("first chunk")
                .expect("first chunk is not an error");
            // Dropped here, the way a comparison that has seen enough drops it.
        };

        let (result, ()) = tokio::join!(pipeline, consumer);
        result.expect("an abandoned stream is not a failure");
    }

    /// An abandoned pipeline stops asking for leaves, rather than fetching the
    /// rest of the object into a queue nobody will read.
    ///
    /// The pipeline returning is what proves it: it only returns once its
    /// launcher has, and the launcher only stops when the queue it pushes into
    /// closes. After that the leaf channel is dropped, so a further push into
    /// it must fail. The launcher is left waiting on the leaf channel rather
    /// than on the queue, which is the state it spends its time in and the one
    /// a push cannot reach it in. The timeout is there so that a pipeline which
    /// goes on waiting for leaves fails the test instead of hanging it.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_abandoned_stream_stops_asking_for_leaves() {
        const PAYLOAD: usize = 100;

        let (_dir, store) = make_store().await;
        let partition = Partition::from([0x0B; 16]);
        let context = Context::from([0x0B; 16]);

        let (leaf_tx, leaf_rx) = channel::<LeafReference>(1);
        let (data_tx, mut data_rx) = channel::<Result<Bytes, StorageError>>(1);
        let pipeline = lore_base::lore_spawn!(fetch_ordered_and_stream(
            store.clone(),
            partition,
            leaf_rx,
            data_tx,
            ReadOptions::default(),
            None,
            None,
        ));

        // Enough queued that the pipeline has something to send after the
        // consumer has taken its one payload and gone.
        let mut first_hash = None;
        for index in 0..4usize {
            let (address, _) =
                put_leaf(&store, partition, context, vec![index as u8; PAYLOAD]).await;
            first_hash.get_or_insert(address.hash);
            leaf_tx
                .send(LeafReference {
                    hash: address.hash,
                    target_offset: (index * PAYLOAD) as u64,
                    expected_size: PAYLOAD as u64,
                    clip: 0..PAYLOAD as u64,
                    context,
                })
                .await
                .expect("queue leaf");
        }

        data_rx
            .recv()
            .await
            .expect("first payload")
            .expect("first payload is not an error");
        drop(data_rx);

        let joined = tokio::time::timeout(std::time::Duration::from_secs(30), pipeline)
            .await
            .expect("the pipeline must return once its consumer is gone")
            .expect("pipeline join");
        joined.expect("an abandoned stream is not a failure");

        assert!(
            leaf_tx
                .send(LeafReference {
                    hash: first_hash.expect("a leaf was queued"),
                    target_offset: 0,
                    expected_size: PAYLOAD as u64,
                    clip: 0..PAYLOAD as u64,
                    context,
                })
                .await
                .is_err(),
            "the pipeline must stop taking leaves once its consumer is gone"
        );
    }

    /// Waits until the pool has taken every leaf, where `capacity` is the channel's whole
    /// capacity and so holding all of it means the channel is empty.
    ///
    /// Awaited rather than sampled. The pool runs on the runtime `lore_spawn!` selects, so
    /// nothing this task does gives it time, and its one blocking step is a budget acquire
    /// against a semaphore the whole process shares. Reserving the capacity parks on the
    /// channel's own wakeup, which the pool triggers as it takes each leaf, so the wait
    /// lasts as long as the pool needs rather than as long as a fixed number of polls.
    async fn drain_leaf_channel(leaf_tx: &Sender<LeafReference>, capacity: usize) {
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            leaf_tx.reserve_many(capacity),
        )
        .await
        .expect("the pool must take every queued leaf before the sink goes")
        .expect("the leaf channel must stay open while the pool runs");
    }

    /// The file pool stops asking for leaves once its sink has gone, and reports nothing.
    ///
    /// [`write_to_file`] reads to the end of the channel unless it has already failed,
    /// so a sink that lets go is a sink with an error of its own to report, and a second one
    /// raised here would mask it: [`defragment_pipeline`] combines the three results with
    /// `and`, which keeps the first.
    ///
    /// The sink is dropped only once every queued leaf has been taken and the pool has had
    /// time to park, which is what makes this a test of the wait on the leaf channel rather
    /// than of the budget recheck. With a leaf still in the channel the recheck reaches the
    /// same answer one leaf later, and a pool that had stopped watching its sink would pass.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_abandoned_write_sink_stops_the_fetch_pool() {
        const PAYLOAD: usize = 100;
        const LEAVES: usize = 4;

        let (_dir, store) = make_store().await;
        let partition = Partition::from([0x0E; 16]);
        let context = Context::from([0x0E; 16]);

        let (leaf_tx, leaf_rx) = channel::<LeafReference>(LEAVES);
        let (data_tx, mut data_rx) = channel::<DataMessage>(1);
        let pool = lore_base::lore_spawn!(fetch_unordered(
            store.clone(),
            partition,
            leaf_rx,
            data_tx,
            ReadOptions::default(),
            None,
            None,
        ));

        // Enough queued that the pool has sends left to make once the sink has taken its
        // one payload and gone.
        let mut first_hash = None;
        for index in 0..LEAVES {
            let (address, _) =
                put_leaf(&store, partition, context, vec![index as u8; PAYLOAD]).await;
            first_hash.get_or_insert(address.hash);
            leaf_tx
                .send(LeafReference {
                    hash: address.hash,
                    target_offset: (index * PAYLOAD) as u64,
                    expected_size: PAYLOAD as u64,
                    clip: 0..PAYLOAD as u64,
                    context,
                })
                .await
                .expect("queue leaf");
        }

        drop(data_rx.recv().await.expect("first payload"));
        drain_leaf_channel(&leaf_tx, LEAVES).await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        drop(data_rx);

        tokio::time::timeout(std::time::Duration::from_secs(30), pool)
            .await
            .expect("the pool must return once its sink is gone")
            .expect("pool join")
            .expect("an abandoned write sink is not a failure of the pool feeding it");

        assert!(
            leaf_tx
                .send(LeafReference {
                    hash: first_hash.expect("a leaf was queued"),
                    target_offset: 0,
                    expected_size: PAYLOAD as u64,
                    clip: 0..PAYLOAD as u64,
                    context,
                })
                .await
                .is_err(),
            "the pool must stop taking leaves once its sink is gone"
        );
    }

    /// A reservation that completes after its queue has closed hands back nothing to spend.
    ///
    /// The whole budget is held until after the queue is gone, so the permit can only be
    /// granted once it is. That is the interleaving the recheck exists for: a pool waiting
    /// for budget cannot be told by a send that it has been abandoned, having nothing to
    /// send until it has the budget to fetch what it would send.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reservation_completing_after_its_queue_closed_yields_nothing() {
        const PAYLOAD: u64 = 100;

        let cost = fragment_permit_count(PAYLOAD as usize);
        let budget: &'static Semaphore = Box::leak(Box::new(Semaphore::new(cost as usize)));
        let held = budget
            .acquire_many(cost)
            .await
            .expect("hold the whole budget");

        let (queue_tx, queue_rx) = channel::<LeafReference>(1);
        let reserve =
            lore_base::lore_spawn!(
                async move { reserve_leaf_budget(budget, &queue_tx, PAYLOAD).await }
            );

        drop(queue_rx);
        drop(held);

        let permit = reserve
            .await
            .expect("reservation join")
            .expect("waiting for budget is not an error");
        assert!(
            permit.is_none(),
            "a reservation for a queue that has closed must hand back no budget to spend"
        );
    }

    /// Handing a payload over holds less than a send of it: it waits for a channel slot and
    /// then sends, so no send future holds the payload across the wait.
    #[test]
    fn a_payload_handover_holds_less_than_a_send() {
        let budget: &'static Semaphore = Box::leak(Box::new(Semaphore::new(1)));
        let permit = budget.try_acquire().expect("an idle budget has a permit");
        let (sender, _receiver) = channel::<Result<Bytes, StorageError>>(1);

        let handover = send_payload(&sender, Bytes::new(), Some(permit));
        let send = sender.send(Ok(Bytes::new()));
        assert!(
            size_of_val(&handover) < size_of_val(&send),
            "handing a payload over holds {} bytes, a send of it {}",
            size_of_val(&handover),
            size_of_val(&send)
        );
    }

    /// A write that fails reports its own error, not the fetch pool's view of it.
    ///
    /// [`defragment_pipeline`] combines the walk, fetch and write results with `and`, which
    /// keeps the first of them, so a pool treating a departed sink as its own failure stands
    /// in front of the error naming the cause. The sink is given room for one leaf so it
    /// rejects an offset past that, and there are more leaves than the data channel holds so
    /// the pool still has sends outstanding when the sink goes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_write_reports_the_sinks_error_and_not_the_pools() {
        const PAYLOAD: usize = 64;
        let leaves = PIPELINE_DATA_CHANNEL_SIZE + 16;

        let (dir, store) = make_store().await;
        let partition = Partition::from([0x0F; 16]);
        let context = Context::from([0x0F; 16]);

        let mut refs = Vec::with_capacity(leaves);
        let mut offset = 0u64;
        for index in 0..leaves {
            let (address, _) =
                put_leaf(&store, partition, context, vec![index as u8; PAYLOAD]).await;
            refs.push(FragmentReference {
                hash: address.hash,
                offset_content: offset,
            });
            offset += PAYLOAD as u64;
        }
        let root_address = put_list(&store, partition, context, &refs, offset).await;

        let options = ReadOptions::default().with_decompress();
        let (root_fragment, root_buffer) = lore_storage::read::load_fragment(
            store.clone(),
            partition,
            root_address,
            options,
            None,
        )
        .await
        .expect("load root list");

        let (file, _) = lore_storage::defragment::open_file_write(
            dir.path().join("truncated.bin"),
            PAYLOAD,
            false,
            false,
        )
        .await
        .expect("create target file");

        let err = defragment_pipeline(
            store.clone(),
            partition,
            root_address,
            root_fragment,
            root_buffer,
            0..offset,
            DefragmentSink::File {
                file,
                size: PAYLOAD,
                unbuffered: None,
            },
            options,
            None,
            None,
        )
        .await
        .expect_err("a write past the end of the sink fails the read");

        assert!(
            err.to_string().contains("out of bounds"),
            "the sink's error must be the one reported, got: {err}"
        );
    }

    /// Delegating store that counts the fragment loads reaching it.
    ///
    /// The walk descends by loading list nodes, so the count is what distinguishes a walk
    /// that stopped from one that ran to the end of the tree sending leaves nobody took.
    struct CountingGetStore {
        inner: Arc<dyn ImmutableStore>,
        gets: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ImmutableStore for CountingGetStore {
        /// Joins the claim of the store this one wraps.
        async fn hold_for_command(
            self: std::sync::Arc<Self>,
        ) -> std::result::Result<
            Option<lore_storage::local::store_lock::StoreGuard>,
            lore_storage::StoreError,
        > {
            lore_storage::ImmutableStore::hold_for_command(self.inner.clone()).await
        }

        async fn get(
            self: Arc<Self>,
            partition: Partition,
            address: Address,
        ) -> Result<lore_storage::store_types::StoreGetData, StoreError> {
            self.gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.clone().get(partition, address).await
        }

        fn is_local(&self) -> bool {
            self.inner.clone().is_local()
        }

        async fn get_metadata(
            self: Arc<Self>,
            partition: Partition,
            address: Address,
        ) -> Result<lore_storage::store_types::StoreGetData, StoreError> {
            self.inner.clone().get_metadata(partition, address).await
        }

        async fn query(
            self: Arc<Self>,
            partition: Partition,
            addresses: &[Address],
            results: &mut [lore_storage::store_types::StoreMatchResult],
        ) -> Result<(), StoreError> {
            self.inner
                .clone()
                .query(partition, addresses, results)
                .await
        }

        async fn put(
            self: Arc<Self>,
            partition: Partition,
            address: Address,
            fragment: Fragment,
            payload: Option<Bytes>,
            force: bool,
        ) -> Result<(), StoreError> {
            self.inner
                .clone()
                .put(partition, address, fragment, payload, force)
                .await
        }

        async fn obliterate(
            self: Arc<Self>,
            partition: Partition,
            address: Address,
            stats: Arc<lore_storage::store_types::StoreObliterateStats>,
        ) -> Result<(), StoreError> {
            self.inner
                .clone()
                .obliterate(partition, address, stats)
                .await
        }

        async fn evict(
            self: Arc<Self>,
            max_capacity: usize,
            sync_data: bool,
            sink: Option<lore_storage::gc_event::GcEventSinkRef>,
        ) -> Result<usize, StoreError> {
            self.inner
                .clone()
                .evict(max_capacity, sync_data, sink)
                .await
        }

        async fn compact(
            self: Arc<Self>,
            max_size: usize,
            at: Option<usize>,
            sync_data: bool,
            sink: Option<lore_storage::gc_event::GcEventSinkRef>,
        ) -> Result<Option<usize>, StoreError> {
            self.inner
                .clone()
                .compact(max_size, at, sync_data, sink)
                .await
        }

        async fn compact_resume_at(self: Arc<Self>) -> Option<usize> {
            self.inner.clone().compact_resume_at().await
        }

        fn max_query_batch(&self) -> Option<usize> {
            None
        }

        async fn flush(self: Arc<Self>, options: FlushOptions) -> Result<(), StoreError> {
            self.inner.clone().flush(options).await
        }

        async fn verify(self: Arc<Self>, heal: bool) -> Result<(), StoreError> {
            self.inner.clone().verify(heal).await
        }

        async fn copy(
            self: Arc<Self>,
            source_partition: Partition,
            source_address: Address,
            destination_partition: Partition,
            destination_context: Context,
            behavior: CopyBehavior,
        ) -> Result<(), StoreError> {
            self.inner
                .clone()
                .copy(
                    source_partition,
                    source_address,
                    destination_partition,
                    destination_context,
                    behavior,
                )
                .await
        }
    }

    /// A two-level tree of `SUBLISTS` sublists holding one leaf each, and its root, loaded.
    ///
    /// Wide rather than deep, because what is being counted is how far along a level the
    /// walk gets before it stops, and a level is where the prefetch window lives.
    async fn put_wide_tree(
        store: &Arc<dyn ImmutableStore>,
        partition: Partition,
        context: Context,
        sublists: usize,
        payload: usize,
    ) -> (Address, u64) {
        let mut entries = Vec::with_capacity(sublists);
        let mut offset = 0u64;
        for index in 0..sublists {
            let (leaf, _) = put_leaf(store, partition, context, vec![index as u8; payload]).await;
            let sublist = put_list(
                store,
                partition,
                context,
                &refs_at(&[(leaf, offset)]),
                payload as u64,
            )
            .await;
            entries.push((sublist, offset));
            offset += payload as u64;
        }
        let root = put_list(store, partition, context, &refs_at(&entries), offset).await;
        (root, offset)
    }

    /// A walk with nobody behind it loads nothing.
    ///
    /// The leaf channel is closed before the walk starts, which is the state it reaches the
    /// moment its pipeline is abandoned. Loading even the first sublist would mean the walk
    /// descends before it looks, and a tree deep enough would then be walked to the bottom.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_abandoned_walk_loads_no_list_nodes() {
        const SUBLISTS: usize = 8;
        const PAYLOAD: usize = 100;

        let (_dir, inner) = make_store().await;
        let partition = Partition::from([0x0C; 16]);
        let context = Context::from([0x0C; 16]);
        let (root_address, total) =
            put_wide_tree(&inner, partition, context, SUBLISTS, PAYLOAD).await;

        let gets = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let store: Arc<dyn ImmutableStore> = Arc::new(CountingGetStore {
            inner,
            gets: gets.clone(),
        });

        let options = ReadOptions::default().with_decompress();
        let (root_fragment, root_buffer) = lore_storage::read::load_fragment(
            store.clone(),
            partition,
            root_address,
            options,
            None,
        )
        .await
        .expect("load root list");
        gets.store(0, std::sync::atomic::Ordering::SeqCst);

        let (leaf_tx, leaf_rx) = channel::<LeafReference>(1);
        drop(leaf_rx);

        walk_fragment_tree(
            store,
            partition,
            root_address,
            root_fragment,
            root_buffer,
            0..total,
            leaf_tx,
            options,
            None,
            None,
        )
        .await
        .expect("an abandoned walk is not a failure");

        assert_eq!(
            gets.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "an abandoned walk must not load a single list node"
        );
    }

    /// A level holding a hole is a level of leaves, which the walk sends on without loading one
    /// of them to learn what tier it is, the hole included.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_level_holding_a_hole_is_walked_without_a_load() {
        let (_dir, inner) = make_store().await;
        let partition = Partition::from([0x1D; 16]);
        let context = Context::from([0x1D; 16]);
        let (leaf_a, _) = put_leaf(&inner, partition, context, vec![0xAA; 100]).await;
        let (leaf_b, _) = put_leaf(&inner, partition, context, vec![0xBB; 100]).await;
        let hole = Address {
            hash: Hash::default(),
            context,
        };
        let root_address = put_list(
            &inner,
            partition,
            context,
            &refs_at(&[(leaf_a, 0), (hole, 100), (leaf_b, 1 << 30)]),
            (1 << 30) + 100,
        )
        .await;

        let gets = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let store: Arc<dyn ImmutableStore> = Arc::new(CountingGetStore {
            inner,
            gets: gets.clone(),
        });
        let options = ReadOptions::default().with_decompress();
        let (root_fragment, root_buffer) = lore_storage::read::load_fragment(
            store.clone(),
            partition,
            root_address,
            options,
            None,
        )
        .await
        .expect("load root list");
        gets.store(0, std::sync::atomic::Ordering::SeqCst);

        let (leaf_tx, mut leaf_rx) = channel::<LeafReference>(4);
        walk_fragment_tree(
            store,
            partition,
            root_address,
            root_fragment,
            root_buffer,
            0..(1 << 30) + 100,
            leaf_tx,
            options,
            None,
            None,
        )
        .await
        .expect("walk the level");

        let mut sent = Vec::new();
        while let Some(leaf) = leaf_rx.recv().await {
            sent.push((leaf.hash.is_zero(), leaf.target_offset, leaf.expected_size));
        }
        assert_eq!(
            sent,
            [
                (false, 0, 100),
                (true, 100, (1 << 30) - 100),
                (false, 1 << 30, 100)
            ]
        );
        assert_eq!(
            gets.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a level holding a hole is known to hold leaves without a load"
        );
    }

    /// A walk abandoned part way through a level stops descending the rest of it.
    ///
    /// The consumer takes one leaf and goes, which is where a content comparison stops. What
    /// is left is a level of sublists the walk has every offset for and no reason to load:
    /// the bound is the prefetch window, since loads already in flight when the leaf channel
    /// closes still land.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_walk_abandoned_part_way_stops_descending() {
        const SUBLISTS: usize = 64;
        const PAYLOAD: usize = 100;

        let (_dir, inner) = make_store().await;
        let partition = Partition::from([0x0D; 16]);
        let context = Context::from([0x0D; 16]);
        let (root_address, total) =
            put_wide_tree(&inner, partition, context, SUBLISTS, PAYLOAD).await;

        let gets = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let store: Arc<dyn ImmutableStore> = Arc::new(CountingGetStore {
            inner,
            gets: gets.clone(),
        });

        let options = ReadOptions::default().with_decompress();
        let (root_fragment, root_buffer) = lore_storage::read::load_fragment(
            store.clone(),
            partition,
            root_address,
            options,
            None,
        )
        .await
        .expect("load root list");
        gets.store(0, std::sync::atomic::Ordering::SeqCst);

        let (leaf_tx, mut leaf_rx) = channel::<LeafReference>(1);
        let walk = lore_base::lore_spawn!(walk_fragment_tree(
            store,
            partition,
            root_address,
            root_fragment,
            root_buffer,
            0..total,
            leaf_tx,
            options,
            None,
            None,
        ));

        leaf_rx.recv().await.expect("first leaf");
        drop(leaf_rx);

        tokio::time::timeout(std::time::Duration::from_secs(30), walk)
            .await
            .expect("the walk must return once its consumer is gone")
            .expect("walk join")
            .expect("an abandoned walk is not a failure");

        let loaded = gets.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            loaded < SUBLISTS,
            "an abandoned walk loaded {loaded} fragments, as many as walking all {SUBLISTS} \
                 sublists would take"
        );
    }

    /// Happy path control: matching leaf sizes assemble cleanly.
    #[tokio::test(flavor = "multi_thread")]
    async fn accepts_well_formed_fragment_list() {
        let (dir, store) = make_store().await;
        let partition = Partition::from([0x02; 16]);
        let context = Context::from([0x02; 16]);

        let (leaf_a_addr, _) = put_leaf(&store, partition, context, vec![0xAA; 100]).await;
        let (leaf_b_addr, _) = put_leaf(&store, partition, context, vec![0xBB; 150]).await;

        let refs = [
            FragmentReference {
                hash: leaf_a_addr.hash,
                offset_content: 0,
            },
            FragmentReference {
                hash: leaf_b_addr.hash,
                offset_content: 100,
            },
        ];
        let root_address = put_list(&store, partition, context, &refs, 250).await;

        let out_path = dir.join("well-formed.bin");
        lore_storage::read::read_into_file(
            store.clone(),
            partition,
            root_address,
            &out_path,
            ".tmp",
            None,
            ReadOptions::default(),
            None,
        )
        .await
        .expect("well-formed read succeeds");

        let content = std::fs::read(&out_path).expect("read output file");
        assert_eq!(content.len(), 250);
        assert!(content[0..100].iter().all(|&b| b == 0xAA));
        assert!(content[100..250].iter().all(|&b| b == 0xBB));
    }

    /// Mixed-tier attack: a root list claims children are leaves (first
    /// ref points to a real leaf) but a later ref points to an
    /// intermediate fragment list. Without the `PayloadFragmented` check
    /// at the leaf fetch, the intermediate list's reference bytes would
    /// be written at the content offset, silently corrupting output.
    #[tokio::test(flavor = "multi_thread")]
    async fn rejects_intermediate_fragment_at_leaf_tier() {
        let (dir, store) = make_store().await;
        let partition = Partition::from([0x03; 16]);
        let context = Context::from([0x03; 16]);

        // Real leaf at offset 0, 100 bytes
        let (leaf_a_addr, _) = put_leaf(&store, partition, context, vec![0xAA; 100]).await;

        // Build a sub-list that also looks like a 100-byte leaf by its
        // size_content (so the contiguity check would pass), but has
        // PayloadFragmented set. The tier check must reject it.
        let (leaf_inner_addr, _) = put_leaf(&store, partition, context, vec![0xBB; 100]).await;
        let sub_refs = [
            FragmentReference {
                hash: leaf_inner_addr.hash,
                offset_content: 100,
            },
            FragmentReference {
                hash: leaf_inner_addr.hash,
                offset_content: 150,
            },
        ];
        let sub_payload = Bytes::copy_from_slice(sub_refs.as_bytes());
        let sub_hash = hash::hash_slice(sub_payload.as_ref());
        let sub_address = Address {
            hash: sub_hash,
            context,
        };
        let sub_fragment = Fragment {
            flags: FragmentFlags::PayloadFragmented.bits(),
            size_payload: sub_payload.len() as u32,
            size_content: 100, // matches the offset delta in the root list below
        };
        store
            .clone()
            .put(
                partition,
                sub_address,
                sub_fragment,
                Some(sub_payload),
                false,
            )
            .await
            .expect("put sub list");

        // Root list: ref A at offset 0 (leaf), ref SUB at offset 100
        // (intermediate). First child is a leaf so walk_fragment_level
        // treats this as a leaf level.
        let refs = [
            FragmentReference {
                hash: leaf_a_addr.hash,
                offset_content: 0,
            },
            FragmentReference {
                hash: sub_hash,
                offset_content: 100,
            },
        ];
        let root_address = put_list(&store, partition, context, &refs, 200).await;

        let out_path = dir.join("mixed-tier.bin");
        let err = lore_storage::read::read_into_file(
            store.clone(),
            partition,
            root_address,
            &out_path,
            ".tmp",
            None,
            ReadOptions::default(),
            None,
        )
        .await
        .expect_err("should reject mixed-tier list");

        assert!(
            err.to_string().contains("intermediate fragment list"),
            "unexpected error: {err}"
        );
    }

    /// Recursion depth limit: a fragment tree deeper than
    /// `MAX_FRAGMENT_TREE_DEPTH` levels must be rejected. Build a chain
    /// of single-reference intermediate lists; each level adds one to
    /// the depth counter.
    #[tokio::test(flavor = "multi_thread")]
    async fn rejects_tree_exceeding_recursion_depth() {
        let (dir, store) = make_store().await;
        let partition = Partition::from([0x04; 16]);
        let context = Context::from([0x04; 16]);

        // Bottom leaf (depth = 0 of the actual data)
        let (leaf_addr, _) = put_leaf(&store, partition, context, vec![0xCC; 64]).await;

        // Build a chain of intermediate lists wrapping the leaf. Each intermediate holds a
        // single reference covering its parent's whole window, which is the only shape a
        // deep chain can take: sublist offsets are absolute, so one child hash cannot sit
        // at two offsets, and a list whose entries disagree with the sizes their parent
        // allots them is rejected on the way down before the depth is ever reached.
        //
        // Every wrap adds one level of walk_fragment_level recursion, and
        // MAX_FRAGMENT_TREE_DEPTH is 8, so a dozen wraps is comfortably past it.
        let mut current_hash = leaf_addr.hash;
        for _ in 0..12 {
            let refs = [FragmentReference {
                hash: current_hash,
                offset_content: 0,
            }];
            let payload = Bytes::copy_from_slice(refs.as_bytes());
            let h = hash::hash_slice(payload.as_ref());
            let addr = Address { hash: h, context };
            let frag = Fragment {
                flags: FragmentFlags::PayloadFragmented.bits(),
                size_payload: payload.len() as u32,
                size_content: 64,
            };
            store
                .clone()
                .put(partition, addr, frag, Some(payload), false)
                .await
                .expect("put intermediate");
            current_hash = h;
        }
        let root_address = Address {
            hash: current_hash,
            context,
        };

        let out_path = dir.join("deep-tree.bin");
        let err = lore_storage::read::read_into_file(
            store.clone(),
            partition,
            root_address,
            &out_path,
            ".tmp",
            None,
            ReadOptions::default(),
            None,
        )
        .await
        .expect_err("should reject tree exceeding recursion depth");

        assert!(
            err.to_string().contains("recursion depth exceeded"),
            "unexpected error: {err}"
        );
    }

    /// Control for the tiling checks below: a two-level tree whose sublists tile their
    /// parent exactly must still read back byte for byte. Every tree the writer
    /// produces has this shape, so a check that rejected it would make existing
    /// repositories unreadable.
    #[tokio::test(flavor = "multi_thread")]
    async fn accepts_a_two_level_tree_that_tiles() {
        let (dir, store) = make_store().await;
        let partition = Partition::from([0x05; 16]);
        let context = Context::from([0x05; 16]);

        let (leaf_a, _) = put_leaf(&store, partition, context, vec![0xAA; 100]).await;
        let (leaf_b, _) = put_leaf(&store, partition, context, vec![0xBB; 150]).await;

        let sub_a = put_list(&store, partition, context, &refs_at(&[(leaf_a, 0)]), 100).await;
        let sub_b = put_list(&store, partition, context, &refs_at(&[(leaf_b, 100)]), 150).await;
        let root = put_list(
            &store,
            partition,
            context,
            &refs_at(&[(sub_a, 0), (sub_b, 100)]),
            250,
        )
        .await;

        let out_path = dir.join("two-level.bin");
        lore_storage::read::read_into_file(
            store.clone(),
            partition,
            root,
            &out_path,
            ".tmp",
            None,
            ReadOptions::default(),
            None,
        )
        .await
        .expect("well-formed two-level read succeeds");

        let content = std::fs::read(&out_path).expect("read output file");
        assert_eq!(content.len(), 250);
        assert!(content[0..100].iter().all(|&b| b == 0xAA));
        assert!(content[100..250].iter().all(|&b| b == 0xBB));
    }

    /// Sibling sublists that skip a range: the second starts past where the first
    /// ended, so [100, 200) is claimed by nobody. Without the tiling check the read
    /// succeeds and the gap is zeros, because the target file is sized up front.
    #[tokio::test(flavor = "multi_thread")]
    async fn rejects_sibling_sublists_that_leave_a_hole() {
        let (dir, store) = make_store().await;
        let partition = Partition::from([0x06; 16]);
        let context = Context::from([0x06; 16]);

        let (leaf_a, _) = put_leaf(&store, partition, context, vec![0xAA; 100]).await;
        let (leaf_b, _) = put_leaf(&store, partition, context, vec![0xBB; 100]).await;

        let sub_a = put_list(&store, partition, context, &refs_at(&[(leaf_a, 0)]), 100).await;
        let sub_b = put_list(&store, partition, context, &refs_at(&[(leaf_b, 200)]), 100).await;
        let root = put_list(
            &store,
            partition,
            context,
            &refs_at(&[(sub_a, 0), (sub_b, 200)]),
            300,
        )
        .await;

        let out_path = dir.join("sibling-hole.bin");
        let err = lore_storage::read::read_into_file(
            store.clone(),
            partition,
            root,
            &out_path,
            ".tmp",
            None,
            ReadOptions::default(),
            None,
        )
        .await
        .expect_err("a gap between siblings should be rejected");

        assert!(
            err.to_string()
                .contains("expands to 100 bytes but its parent's list gives it 200"),
            "unexpected error: {err}"
        );
    }

    /// Sublists that tile from the start but stop short of the parent's declared size.
    /// The hole is the tail of the file rather than a gap in the middle, and reads back
    /// the same way: zeros, no error.
    #[tokio::test(flavor = "multi_thread")]
    async fn rejects_sublists_that_stop_short_of_the_parent() {
        let (dir, store) = make_store().await;
        let partition = Partition::from([0x07; 16]);
        let context = Context::from([0x07; 16]);

        let (leaf_a, _) = put_leaf(&store, partition, context, vec![0xAA; 100]).await;
        let (leaf_b, _) = put_leaf(&store, partition, context, vec![0xBB; 100]).await;

        let sub_a = put_list(&store, partition, context, &refs_at(&[(leaf_a, 0)]), 100).await;
        let sub_b = put_list(&store, partition, context, &refs_at(&[(leaf_b, 100)]), 100).await;
        let root = put_list(
            &store,
            partition,
            context,
            &refs_at(&[(sub_a, 0), (sub_b, 100)]),
            300,
        )
        .await;

        let out_path = dir.join("short-tail.bin");
        let err = lore_storage::read::read_into_file(
            store.clone(),
            partition,
            root,
            &out_path,
            ".tmp",
            None,
            ReadOptions::default(),
            None,
        )
        .await
        .expect_err("a short tail should be rejected");

        assert!(
            err.to_string().contains(
                "at content offset 100 expands to 100 bytes but its parent's list gives it 200"
            ),
            "unexpected error: {err}"
        );
    }

    /// An empty first sublist. Accepting it stands for the whole level, so a root
    /// claiming 200 bytes yields a wholly zero-filled file and its second sublist is
    /// never looked at.
    ///
    /// The empty list is a payload too short to hold one `FragmentReference` rather
    /// than a zero-length one, because the store rejects `size_payload == 0` at `put`.
    /// `as_type_slice` rounds down, so any payload under 40 bytes reads as no entries.
    #[tokio::test(flavor = "multi_thread")]
    async fn rejects_an_empty_sublist() {
        let (dir, store) = make_store().await;
        let partition = Partition::from([0x08; 16]);
        let context = Context::from([0x08; 16]);

        let (leaf_b, _) = put_leaf(&store, partition, context, vec![0xBB; 100]).await;

        let stub = Bytes::from_static(&[0u8; 8]);
        let sub_empty = Address {
            hash: hash::hash_slice(stub.as_ref()),
            context,
        };
        lore_storage::test_util::accepting_unvalidated_puts(store.clone().put(
            partition,
            sub_empty,
            Fragment {
                flags: FragmentFlags::PayloadFragmented.bits(),
                size_payload: stub.len() as u32,
                size_content: 100,
            },
            Some(stub),
            false,
        ))
        .await
        .expect("put empty sublist");
        let sub_b = put_list(&store, partition, context, &refs_at(&[(leaf_b, 100)]), 100).await;
        let root = put_list(
            &store,
            partition,
            context,
            &refs_at(&[(sub_empty, 0), (sub_b, 100)]),
            200,
        )
        .await;

        let out_path = dir.join("empty-sublist.bin");
        let err = lore_storage::read::read_into_file(
            store.clone(),
            partition,
            root,
            &out_path,
            ".tmp",
            None,
            ReadOptions::default(),
            None,
        )
        .await
        .expect_err("an empty sublist should be rejected");

        assert!(
            err.to_string().contains("is empty"),
            "unexpected error: {err}"
        );
    }

    /// A sublist that expands to zero bytes. Like an empty list, it stands in for no
    /// content at all, which is the zero hash's job and never a list's.
    #[tokio::test(flavor = "multi_thread")]
    async fn rejects_a_sublist_that_expands_to_nothing() {
        let (dir, store) = make_store().await;
        let partition = Partition::from([0x0C; 16]);
        let context = Context::from([0x0C; 16]);

        let (leaf_a, _) = put_leaf(&store, partition, context, vec![0xAA; 100]).await;
        let (leaf_b, _) = put_leaf(&store, partition, context, vec![0xBB; 100]).await;

        // Distinct payloads: two lists differing only in `size_content` hash the same
        // and the store rejects the second as a collision.
        //
        // The root's own entries are strictly increasing, so the only fault in this tree is
        // the one under test. A root placing both sublists at the same offset would be
        // rejected for that instead, before either is ever loaded.
        let sub_zero = lore_storage::test_util::accepting_unvalidated_puts(put_list(
            &store,
            partition,
            context,
            &refs_at(&[(leaf_b, 0)]),
            0,
        ))
        .await;
        let sub_a = put_list(&store, partition, context, &refs_at(&[(leaf_a, 100)]), 100).await;
        let root = put_list(
            &store,
            partition,
            context,
            &refs_at(&[(sub_zero, 0), (sub_a, 100)]),
            200,
        )
        .await;

        let out_path = dir.join("zero-expansion.bin");
        let err = lore_storage::read::read_into_file(
            store.clone(),
            partition,
            root,
            &out_path,
            ".tmp",
            None,
            ReadOptions::default(),
            None,
        )
        .await
        .expect_err("a sublist expanding to nothing should be rejected");

        assert!(
            err.to_string().contains("expands to zero bytes"),
            "unexpected error: {err}"
        );
    }

    /// A zero hash in a list is a hole: nothing is loaded for it, and it reads as zeros.
    #[tokio::test(flavor = "multi_thread")]
    async fn reads_a_hole_in_a_fragment_list_as_zeros() {
        let (dir, store) = make_store().await;
        let partition = Partition::from([0x0D; 16]);
        let context = Context::from([0x0D; 16]);

        let (leaf_a, _) = put_leaf(&store, partition, context, vec![0xAA; 100]).await;
        let zero = Address {
            hash: Hash::default(),
            context,
        };
        let root = put_list(
            &store,
            partition,
            context,
            &refs_at(&[(leaf_a, 0), (zero, 100)]),
            200,
        )
        .await;

        let out_path = dir.join("zero-hash.bin");
        lore_storage::read::read_into_file(
            store.clone(),
            partition,
            root,
            &out_path,
            ".tmp",
            None,
            ReadOptions::default(),
            None,
        )
        .await
        .expect("a hole reads as zeros");

        let mut expected = vec![0xAA; 100];
        expected.resize(200, 0);
        assert_eq!(std::fs::read(&out_path).expect("read the output"), expected);
    }

    /// A hole is only ever a leaf: a level holding one is a level of leaves, so a sublist
    /// beside a hole is refused when its fetch finds a list where a leaf belongs.
    #[tokio::test(flavor = "multi_thread")]
    async fn rejects_a_zero_hash_among_intermediate_entries() {
        let (dir, store) = make_store().await;
        let partition = Partition::from([0x0F; 16]);
        let context = Context::from([0x0F; 16]);

        let (leaf_a, _) = put_leaf(&store, partition, context, vec![0xAA; 100]).await;
        let zero = Address {
            hash: Hash::default(),
            context,
        };

        let sub_a = put_list(&store, partition, context, &refs_at(&[(leaf_a, 0)]), 100).await;
        let root = put_list(
            &store,
            partition,
            context,
            &refs_at(&[(sub_a, 0), (zero, 100)]),
            200,
        )
        .await;

        let out_path = dir.join("zero-hash-intermediate.bin");
        let err = lore_storage::read::read_into_file(
            store.clone(),
            partition,
            root,
            &out_path,
            ".tmp",
            None,
            ReadOptions::default(),
            None,
        )
        .await
        .expect_err("a zero hash among intermediate entries should be rejected");

        assert!(
            err.to_string().contains("expected leaf fragment"),
            "unexpected error: {err}"
        );
    }

    /// One level down, where the sublist reaches `walk_leaf_level` straight from
    /// `walk_intermediate_level`: a sublist that is one hole reads as zeros.
    #[tokio::test(flavor = "multi_thread")]
    async fn reads_a_sublist_that_is_one_hole_as_zeros() {
        let (dir, store) = make_store().await;
        let partition = Partition::from([0x0E; 16]);
        let context = Context::from([0x0E; 16]);

        let (leaf_a, _) = put_leaf(&store, partition, context, vec![0xAA; 100]).await;
        let zero = Address {
            hash: Hash::default(),
            context,
        };

        let sub_a = put_list(&store, partition, context, &refs_at(&[(leaf_a, 0)]), 100).await;
        let sub_zero = put_list(&store, partition, context, &refs_at(&[(zero, 100)]), 100).await;
        let root = put_list(
            &store,
            partition,
            context,
            &refs_at(&[(sub_a, 0), (sub_zero, 100)]),
            200,
        )
        .await;

        let out_path = dir.join("zero-hash-sublist.bin");
        lore_storage::read::read_into_file(
            store.clone(),
            partition,
            root,
            &out_path,
            ".tmp",
            None,
            ReadOptions::default(),
            None,
        )
        .await
        .expect("a sublist that is one hole reads as zeros");

        let mut expected = vec![0xAA; 100];
        expected.resize(200, 0);
        assert_eq!(std::fs::read(&out_path).expect("read the output"), expected);
    }

    /// The other half of the same acceptance: an empty list at the root, where there is
    /// no parent entry to check it against. `walk_fragment_level` returned `Ok` and the
    /// pipeline wrote nothing at all into a file already sized to 100 bytes.
    #[tokio::test(flavor = "multi_thread")]
    async fn rejects_an_empty_root_list() {
        let (dir, store) = make_store().await;
        let partition = Partition::from([0x0B; 16]);
        let context = Context::from([0x0B; 16]);

        let stub = Bytes::from_static(&[1u8; 8]);
        let root = Address {
            hash: hash::hash_slice(stub.as_ref()),
            context,
        };
        lore_storage::test_util::accepting_unvalidated_puts(store.clone().put(
            partition,
            root,
            Fragment {
                flags: FragmentFlags::PayloadFragmented.bits(),
                size_payload: stub.len() as u32,
                size_content: 100,
            },
            Some(stub),
            false,
        ))
        .await
        .expect("put empty root list");

        let out_path = dir.join("empty-root.bin");
        let err = lore_storage::read::read_into_file(
            store.clone(),
            partition,
            root,
            &out_path,
            ".tmp",
            None,
            ReadOptions::default(),
            None,
        )
        .await
        .expect_err("an empty root list should be rejected");

        assert!(
            err.to_string().contains("fragment list is empty"),
            "unexpected error: {err}"
        );
    }

    /// A sublist whose own first offset disagrees with where its parent places it. The
    /// leaves are then written at offsets the parent never accounted for, which both
    /// leaves a hole and overwrites a sibling's range.
    #[tokio::test(flavor = "multi_thread")]
    async fn rejects_a_sublist_that_disagrees_with_its_parent_offset() {
        let (dir, store) = make_store().await;
        let partition = Partition::from([0x09; 16]);
        let context = Context::from([0x09; 16]);

        let (leaf_a, _) = put_leaf(&store, partition, context, vec![0xAA; 100]).await;
        let (leaf_b, _) = put_leaf(&store, partition, context, vec![0xBB; 100]).await;

        let sub_a = put_list(&store, partition, context, &refs_at(&[(leaf_a, 0)]), 100).await;
        // Parent places this at 100; the sublist itself claims to start at 0.
        let sub_b = put_list(&store, partition, context, &refs_at(&[(leaf_b, 0)]), 100).await;
        let root = put_list(
            &store,
            partition,
            context,
            &refs_at(&[(sub_a, 0), (sub_b, 100)]),
            200,
        )
        .await;

        let out_path = dir.join("offset-disagreement.bin");
        let err = lore_storage::read::read_into_file(
            store.clone(),
            partition,
            root,
            &out_path,
            ".tmp",
            None,
            ReadOptions::default(),
            None,
        )
        .await
        .expect_err("a sublist contradicting its parent should be rejected");

        assert!(
            err.to_string().contains("parent entry places it at 100"),
            "unexpected error: {err}"
        );
    }

    /// A payload must stay charged to the fragment budget until the caller has taken
    /// it. Releasing at load bounds only the fetch, leaving the payloads themselves to
    /// pile up in a queue sized for 262,144 of them under the default budget.
    ///
    /// Budget for two payloads, four leaves, and a caller that stops consuming: the
    /// pipeline must run out of budget and stay out of it. With the permit released at
    /// load, all four load, all four permits come back, and the budget reads full while
    /// nothing has been delivered.
    #[tokio::test(flavor = "multi_thread")]
    async fn payloads_stay_charged_to_the_budget_until_the_caller_takes_them() {
        const LEAVES: usize = 4;
        const PAYLOAD: usize = 100;
        let charged = 2 * FRAGMENT_MINIMUM_COST_KIB as usize;

        let (_dir, store) = make_store().await;
        let partition = Partition::from([0x0A; 16]);
        let context = Context::from([0x0A; 16]);

        // Leaked so the pipeline can hold `SemaphorePermit<'static>` against a budget
        // this test owns; sampling the global one is unreliable because every other
        // test in the binary draws on it.
        let budget: &'static Semaphore = Box::leak(Box::new(Semaphore::new(charged)));

        let (leaf_tx, leaf_rx) = channel::<LeafReference>(LEAVES);
        for index in 0..LEAVES {
            let (address, _) =
                put_leaf(&store, partition, context, vec![index as u8; PAYLOAD]).await;
            leaf_tx
                .send(LeafReference {
                    hash: address.hash,
                    target_offset: (index * PAYLOAD) as u64,
                    expected_size: PAYLOAD as u64,
                    clip: 0..PAYLOAD as u64,
                    context,
                })
                .await
                .expect("queue leaf");
        }
        drop(leaf_tx);

        // One slot, so only the first payload leaves the pipeline's accounting.
        let (data_tx, mut data_rx) = channel::<Result<Bytes, StorageError>>(1);
        let pipeline = lore_base::lore_spawn!(fetch_ordered_and_stream_from(
            budget,
            store.clone(),
            partition,
            leaf_rx,
            data_tx,
            ReadOptions::default(),
            None,
            None,
        ));

        // Wait for the pipeline to reach the budget, rather than assuming it got there.
        let mut waited = 0;
        while budget.available_permits() > 0 && waited < 100 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            waited += 1;
        }
        assert_eq!(
            budget.available_permits(),
            0,
            "pipeline never took the budget it needs for payloads it is holding"
        );

        // And stays there: the state above is momentary while permits are released at
        // load, permanent while they travel with the payload.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(
            budget.available_permits(),
            0,
            "budget came back while payloads were still undelivered"
        );

        // Draining releases them in order, and the walk completes.
        for index in 0..LEAVES {
            let payload = data_rx
                .recv()
                .await
                .expect("payload")
                .expect("payload must not be an error");
            assert_eq!(payload.len(), PAYLOAD);
            assert!(
                payload.iter().all(|&byte| byte == index as u8),
                "payloads must arrive in list order"
            );
        }
        pipeline
            .await
            .expect("pipeline join")
            .expect("pipeline result");
        assert_eq!(
            budget.available_permits(),
            charged,
            "every permit must come back once the payloads are delivered"
        );
    }

    /// Stores `part` in `mode` under the hash of its content, returning the fragment and payload
    /// stored; `NoCompression` stores it as it is.
    async fn put_stored_leaf(
        store: &Arc<dyn ImmutableStore>,
        partition: Partition,
        context: Context,
        part: &[u8],
        mode: lore_storage::CompressionMode,
    ) -> (Address, Fragment, Bytes) {
        let raw = Fragment {
            flags: 0,
            size_payload: part.len() as u32,
            size_content: part.len() as u64,
        };
        let (fragment, payload) = match mode {
            lore_storage::CompressionMode::NoCompression => (raw, Bytes::copy_from_slice(part)),
            mode => lore_storage::compress(raw, part, mode).expect("compress leaf"),
        };
        let address = Address {
            hash: hash::hash_slice(part),
            context,
        };
        store
            .clone()
            .put(partition, address, fragment, Some(payload.clone()), false)
            .await
            .expect("put leaf");
        (address, fragment, payload)
    }

    /// The root list over `entries` for `size_content` bytes, as the leaf pipeline takes it.
    fn list_over(entries: &[(Address, u64)], size_content: u64) -> (Fragment, Bytes) {
        let list = Bytes::copy_from_slice(refs_at(entries).as_bytes());
        let fragment = Fragment {
            flags: FragmentFlags::PayloadFragmented.bits(),
            size_payload: list.len() as u32,
            size_content,
        };
        (fragment, list)
    }

    /// The leaf pipeline delivers every leaf whole and in content order with its fragment: as stored
    /// without `decompress`, whatever its codec, and expanded with it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_leaf_pipeline_delivers_leaves_as_the_options_ask() {
        use lore_storage::CompressionMode;

        let (_dir, store) = make_store().await;
        let partition = Partition::from([0x0C; 16]);
        let context = Context::from([0x0C; 16]);
        let content: Vec<u8> = (0..3 * 4096u32).map(|i| (i % 7) as u8).collect();

        let mut entries = Vec::new();
        let mut leaves = Vec::new();
        for (index, mode) in [
            CompressionMode::Zstd,
            CompressionMode::Lz4,
            CompressionMode::NoCompression,
        ]
        .into_iter()
        .enumerate()
        {
            let part = &content[index * 4096..(index + 1) * 4096];
            let (address, fragment, payload) =
                put_stored_leaf(&store, partition, context, part, mode).await;
            entries.push((address, (index * 4096) as u64));
            // Read back local, as the store holds the payload.
            let held = Fragment {
                flags: fragment.flags | FragmentFlags::PayloadStoredLocal.bits(),
                ..fragment
            };
            leaves.push((held, payload));
        }
        assert_ne!(leaves[0].0.flags & FragmentFlags::PayloadCompressed, 0);
        assert_ne!(leaves[1].0.flags & FragmentFlags::PayloadCompressed, 0);

        for options in [
            ReadOptions::default().no_decompress(),
            ReadOptions::default(),
        ] {
            let (fragment, list) = list_over(&entries, content.len() as u64);
            let (tx, mut rx) = channel(entries.len());
            defragment_pipeline_leaves(
                store.clone(),
                partition,
                Address::default(),
                fragment,
                list,
                tx,
                options,
                None,
                None,
            )
            .await
            .expect("leaf pipeline");

            let mut delivered = Vec::new();
            while let Ok(leaf) = rx.try_recv() {
                delivered.push(leaf.expect("leaf"));
            }
            assert_eq!(delivered.len(), 3);
            for (index, (fragment, payload)) in delivered.into_iter().enumerate() {
                if options.decompress {
                    assert_eq!(fragment.flags & FragmentFlags::PayloadCompressed, 0);
                    assert_eq!(payload, content[index * 4096..(index + 1) * 4096]);
                } else {
                    assert_eq!((fragment, payload), leaves[index], "leaf {index} as stored");
                }
            }
        }
    }

    /// A leaf the store does not hold fails the leaf pipeline rather than ending it short.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_leaf_pipeline_fails_on_a_missing_leaf() {
        let (_dir, store) = make_store().await;
        let partition = Partition::from([0x0D; 16]);
        let context = Context::from([0x0D; 16]);
        let (present, _) = put_leaf(&store, partition, context, vec![0xAA; 100]).await;
        let missing = Address {
            hash: hash::hash_slice(&[0xBB; 100]),
            context,
        };

        let (fragment, list) = list_over(&[(present, 0), (missing, 100)], 200);
        let (tx, _rx) = channel(2);
        let result = defragment_pipeline_leaves(
            store,
            partition,
            Address::default(),
            fragment,
            list,
            tx,
            ReadOptions::default().no_decompress(),
            None,
            None,
        )
        .await;
        assert!(result.is_err());
    }

    /// The leaf pipeline sends a hole as a hole, a fragment with no payload covering its length,
    /// and zeros stored as content as the fragment holding them: the delivery keeps a range with no
    /// data apart from written zeros.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_leaf_pipeline_sends_a_hole_as_a_fragment_with_no_payload() {
        let (_dir, store) = make_store().await;
        let partition = Partition::from([0x0E; 16]);
        let context = Context::from([0x0E; 16]);
        let (zeros, _) = put_leaf(&store, partition, context, vec![0u8; 100]).await;
        let hole = Address {
            hash: Hash::default(),
            context,
        };

        let (fragment, list) = list_over(&[(zeros, 0), (hole, 100)], 300);
        let (tx, mut rx) = channel(2);
        defragment_pipeline_leaves(
            store,
            partition,
            Address::default(),
            fragment,
            list,
            tx,
            ReadOptions::default(),
            None,
            None,
        )
        .await
        .expect("leaf pipeline");

        let mut delivered = Vec::new();
        while let Ok(leaf) = rx.try_recv() {
            delivered.push(leaf.expect("leaf"));
        }
        assert_eq!(delivered.len(), 2);
        let (written, payload) = &delivered[0];
        assert_ne!(written.size_payload, 0, "written zeros are stored content");
        assert_eq!(
            (written.size_content, payload.as_ref()),
            (100, &[0u8; 100][..])
        );
        let (hole, payload) = &delivered[1];
        assert_eq!(
            (hole.size_payload, hole.size_content, payload.len()),
            (0, 200, 0),
            "a hole is a fragment with no payload"
        );
    }

    /// Bytes of each leaf of [`two_level_list`].
    const LEAF_BYTES: usize = 1024;

    /// Content of `sublists` lists of `leaves` leaves of [`LEAF_BYTES`] bytes each, under a root
    /// list. The lists and every leaf but the last of each list are stored in `store`, so that
    /// each task that loads one reads it from a packfile. The last leaf of each list is served by
    /// the stand-in remote alone ([`lore_storage::test_util::serve_remote`]), so that a load
    /// fetches it, and a read with the cache on stores its payload in `store` from the task that
    /// fetched it, a packfile write. The root is stored as well. Answers the root's address,
    /// fragment and payload, and the content.
    async fn two_level_list(
        store: &Arc<dyn ImmutableStore>,
        partition: Partition,
        context: Context,
        sublists: u8,
        leaves: u8,
    ) -> (Address, Fragment, Bytes, Vec<u8>) {
        let mut content = Vec::new();
        let mut root_entries = Vec::new();
        for sublist in 0..sublists {
            let sublist_start = content.len() as u64;
            let mut refs = Vec::new();
            for leaf in 0..leaves {
                let payload = vec![sublist.wrapping_mul(leaves).wrapping_add(leaf); LEAF_BYTES];
                let address = if leaf + 1 == leaves {
                    let address = Address {
                        hash: hash::hash_slice(&payload),
                        context,
                    };
                    let fragment = Fragment {
                        flags: 0,
                        size_payload: LEAF_BYTES as u32,
                        size_content: LEAF_BYTES as u64,
                    };
                    lore_storage::test_util::serve_remote(
                        address,
                        fragment,
                        Bytes::from(payload.clone()),
                    );
                    address
                } else {
                    put_leaf(store, partition, context, payload.clone()).await.0
                };
                refs.push(FragmentReference {
                    hash: address.hash,
                    offset_content: content.len() as u64,
                });
                content.extend_from_slice(&payload);
            }
            let sublist_address = put_list(
                store,
                partition,
                context,
                &refs,
                content.len() as u64 - sublist_start,
            )
            .await;
            root_entries.push((sublist_address, sublist_start));
        }
        let size = content.len() as u64;
        let root = put_list(store, partition, context, &refs_at(&root_entries), size).await;
        let (fragment, payload) = list_over(&root_entries, size);
        (root, fragment, payload, content)
    }

    /// Sublists, and leaves per sublist, of [`two_level_list`]'s content in these tests.
    const SUBLISTS: u8 = 3;
    const LEAVES: u8 = 4;

    /// The reads from the store's packfiles of a read of [`two_level_list`]'s content handed its
    /// root: one for each sublist and for each leaf the store holds.
    const PACKFILE_READS: u64 = SUBLISTS as u64 * LEAVES as u64;

    /// The fewest writes the store queues for a read of [`two_level_list`]'s content with the
    /// cache on: one for each leaf fetched from the remote, whose payload it stores.
    const FETCHED_LEAF_WRITES: u64 = SUBLISTS as u64;

    /// A pipeline writing a file from lists and leaves it loads from the store, and from the remote
    /// for the leaves it lacks, carries the scope it is polled in to every task it spawns, at each
    /// level of the lists and for each leaf. It reads with the cache on, so each fetched leaf's
    /// payload is stored from its fetch task. So the store's writes of the fetched leaves and the
    /// file's writes queue at normal priority outside every scope and at high inside a
    /// high-priority scope, and inside a top-priority scope every read and write queues at top.
    #[tokio::test]
    async fn a_pipeline_fetching_from_the_remote_carries_its_scope_to_every_task() {
        use lore_io::pool::scope::Priority;
        let partition = Partition::from([0x2B; 16]);
        let context = Context::from([0x2B; 16]);
        for scope in Priority::ALL {
            let (dir, store) = make_store().await;
            let (root, fragment, payload, content) =
                two_level_list(&store, partition, context, SUBLISTS, LEAVES).await;
            let size = content.len() as u64;
            let (file, _) = lore_storage::defragment::open_file_write(
                dir.path().join("target.bin"),
                size as usize,
                false,
                false,
            )
            .await
            .expect("create target file");
            let pipeline = defragment_pipeline(
                store.clone(),
                partition,
                root,
                fragment,
                payload,
                0..size,
                DefragmentSink::File {
                    file,
                    size: size as usize,
                    unbuffered: None,
                },
                ReadOptions::default().with_decompress().with_cache(),
                crate::store_fixture::stand_in_session(),
                None,
            );
            let (written, counts) = crate::queued_at::queued_in_scope(scope, pipeline).await;
            written.expect("the pipeline writes the file");

            assert_eq!(
                std::fs::read(dir.path().join("target.bin")).expect("read the file"),
                content
            );
            crate::queued_at::assert_queued_at(
                scope,
                counts,
                PACKFILE_READS,
                u64::from(SUBLISTS * LEAVES) + FETCHED_LEAF_WRITES,
                "a file's pipeline",
            );
        }
    }

    /// A pipeline writing a file opened unbuffered carries its scope to the tasks of the file's
    /// writes, as [`a_pipeline_fetching_from_the_remote_carries_its_scope_to_every_task`] checks
    /// for a file written through the file cache: the unbuffered writes, and where the volume
    /// refuses those, the writes through the file cache the writer falls back to.
    #[cfg(target_family = "windows")]
    #[tokio::test]
    async fn an_unbuffered_pipeline_carries_its_scope_to_every_write() {
        use lore_io::pool::scope::Priority;
        use lore_io::unbuffered::test_util::Refusal;
        use lore_io::unbuffered::test_util::refuse_unbuffered;
        let partition = Partition::from([0x2C; 16]);
        let context = Context::from([0x2C; 16]);
        for refused in [false, true] {
            for scope in Priority::ALL {
                let (dir, store) = make_store().await;
                let (root, fragment, payload, content) =
                    two_level_list(&store, partition, context, SUBLISTS, LEAVES).await;
                let size = content.len() as u64;
                let target = dir.path().join("target");
                std::fs::create_dir(&target).expect("create the target directory");
                if refused {
                    refuse_unbuffered(&target, Refusal::Write);
                }
                let path = target.join("target.bin");
                let (file, unbuffered) =
                    lore_storage::defragment::open_file_write(&path, size as usize, false, true)
                        .await
                        .expect("create target file");
                assert!(unbuffered, "the volume takes unbuffered writes");
                let before = lore_io::unbuffered_fallbacks();
                let pipeline = defragment_pipeline(
                    store.clone(),
                    partition,
                    root,
                    fragment,
                    payload,
                    0..size,
                    DefragmentSink::File {
                        file,
                        size: size as usize,
                        unbuffered: Some(path.clone()),
                    },
                    ReadOptions::default().with_decompress().with_cache(),
                    crate::store_fixture::stand_in_session(),
                    None,
                );
                let (written, counts) = crate::queued_at::queued_in_scope(scope, pipeline).await;
                written.expect("the pipeline writes the file");

                assert_eq!(std::fs::read(&path).expect("read the file"), content);
                if refused {
                    assert!(
                        lore_io::unbuffered_fallbacks() > before,
                        "the refused writes fall back to the file cache"
                    );
                }
                crate::queued_at::assert_queued_at(
                    scope,
                    counts,
                    PACKFILE_READS,
                    FETCHED_LEAF_WRITES + 1,
                    "an unbuffered file's pipeline",
                );
            }
        }
    }

    /// A pipeline streaming content it loads from the store and the remote carries its scope to
    /// every task it spawns, as [`a_pipeline_fetching_from_the_remote_carries_its_scope_to_every_task`]
    /// checks for a file's.
    #[tokio::test]
    async fn a_streaming_pipeline_carries_its_scope_to_every_task() {
        use lore_io::pool::scope::Priority;
        let partition = Partition::from([0x2C; 16]);
        let context = Context::from([0x2C; 16]);
        for scope in Priority::ALL {
            let (_dir, store) = make_store().await;
            let (root, fragment, payload, content) =
                two_level_list(&store, partition, context, SUBLISTS, LEAVES).await;
            let (sender, mut receiver) = channel(content.len());
            let pipeline = defragment_pipeline(
                store.clone(),
                partition,
                root,
                fragment,
                payload,
                0..content.len() as u64,
                DefragmentSink::Stream { sender },
                ReadOptions::default().with_decompress().with_cache(),
                crate::store_fixture::stand_in_session(),
                None,
            );
            let (streamed, counts) = crate::queued_at::queued_in_scope(scope, pipeline).await;
            streamed.expect("the pipeline streams the content");

            let mut received = Vec::new();
            while let Ok(piece) = receiver.try_recv() {
                received.extend_from_slice(&piece.expect("a piece"));
            }
            assert_eq!(received, content);
            crate::queued_at::assert_queued_at(
                scope,
                counts,
                PACKFILE_READS,
                FETCHED_LEAF_WRITES,
                "a streaming pipeline",
            );
        }
    }

    /// A streamed read of content it loads from the store and the remote carries its scope to the
    /// pipeline it spawns, and through it to every task the pipeline spawns.
    #[tokio::test]
    async fn a_streamed_read_carries_its_scope_to_its_pipeline() {
        use lore_io::pool::scope::Priority;
        let partition = Partition::from([0x2E; 16]);
        let context = Context::from([0x2E; 16]);
        for scope in Priority::ALL {
            let (_dir, store) = make_store().await;
            let (root, _fragment, _payload, content) =
                two_level_list(&store, partition, context, SUBLISTS, LEAVES).await;
            let (sender, mut receiver) = channel(content.len());
            let read = lore_storage::read::read_stream(
                store.clone(),
                partition,
                root,
                None,
                ReadOptions::default().with_cache(),
                sender,
                crate::store_fixture::stand_in_session(),
            );
            let (streamed, counts) = crate::queued_at::queued_in_scope(scope, async {
                let streamed = read.await;
                let mut received = Vec::new();
                while let Some(piece) = receiver.recv().await {
                    received.extend_from_slice(&piece.expect("a piece"));
                }
                streamed.map(|_| received)
            })
            .await;

            assert_eq!(streamed.expect("the read streams the content"), content);
            crate::queued_at::assert_queued_at(
                scope,
                counts,
                PACKFILE_READS + 1,
                FETCHED_LEAF_WRITES,
                "a streamed read",
            );
        }
    }

    /// A resolved read streaming the leaves of content it loads from the store and the remote
    /// carries its scope to the pipeline it spawns, and through it to every task the pipeline
    /// spawns.
    #[tokio::test]
    async fn a_resolved_stream_carries_its_scope_to_its_pipeline() {
        use lore_base::types::KeyType;
        use lore_io::pool::scope::Priority;
        use lore_storage::local::mutable_store::LocalMutableStore;
        use lore_storage::local::mutable_store::MutableStoreSettings;
        use lore_storage::mutable_store::MutableStore;
        let partition = Partition::from([0x2F; 16]);
        let context = Context::from([0x2F; 16]);
        for scope in Priority::ALL {
            let (dir, store) = make_store().await;
            let (root, _fragment, _payload, content) =
                two_level_list(&store, partition, context, SUBLISTS, LEAVES).await;
            let mutable: Arc<dyn MutableStore> = Arc::new(
                LocalMutableStore::new(
                    Some(PathBuf::from(dir.as_ref())),
                    MutableStoreSettings::default(),
                    store.clone(),
                )
                .await
                .expect("create mutable store"),
            );
            let key = hash::hash_slice(b"a key naming the listed content");
            mutable
                .clone()
                .store(partition, key, root.hash, KeyType::Resolve)
                .await
                .expect("publish the mapping");
            let (sender, mut receiver) = channel(content.len());
            let read = lore_storage::read::read_resolved_stream(
                store.clone(),
                mutable,
                partition,
                key,
                context,
                0,
                ReadOptions::default().with_decompress().with_cache(),
                sender,
                crate::store_fixture::stand_in_session(),
            );
            let (streamed, counts) = crate::queued_at::queued_in_scope(scope, async {
                let streamed = read.await;
                let mut received = Vec::new();
                while let Some(leaf) = receiver.recv().await {
                    received.extend_from_slice(&leaf.expect("a leaf").1);
                }
                streamed.map(|_| received)
            })
            .await;

            assert_eq!(streamed.expect("the read streams the leaves"), content);
            crate::queued_at::assert_queued_at(
                scope,
                counts,
                PACKFILE_READS + 1,
                FETCHED_LEAF_WRITES,
                "a resolved stream",
            );
        }
    }

    /// A read into a caller's buffer of content it loads from the store and the remote carries its
    /// scope to every subread it spawns, at each level of the lists.
    #[tokio::test]
    async fn a_read_into_a_buffer_carries_its_scope_to_every_subread() {
        use lore_io::pool::scope::Priority;
        let partition = Partition::from([0x2D; 16]);
        let context = Context::from([0x2D; 16]);
        for scope in Priority::ALL {
            let (_dir, store) = make_store().await;
            let (root, fragment, payload, content) =
                two_level_list(&store, partition, context, SUBLISTS, LEAVES).await;
            let mut memory = vec![0u8; content.len()];
            // SAFETY: `memory` outlives the read, which returns once every handle to it is gone.
            let target =
                unsafe { lore_storage::CallerBuffer::new(memory.as_mut_ptr(), memory.len()) };
            let read = read_defragment(
                store.clone(),
                partition,
                root,
                0..content.len(),
                fragment,
                payload,
                target,
                ReadOptions::default().with_decompress().with_cache(),
                0,
                crate::store_fixture::stand_in_session(),
            );
            let (done, counts) = crate::queued_at::queued_in_scope(scope, read).await;
            done.expect("the read fills the buffer");

            assert_eq!(memory, content);
            crate::queued_at::assert_queued_at(
                scope,
                counts,
                PACKFILE_READS,
                FETCHED_LEAF_WRITES,
                "a read into a buffer",
            );
        }
    }
}

mod whole_leaf {
    use super::*;

    fn zstd(size_payload: u32, size_content: u64) -> Fragment {
        Fragment {
            flags: FragmentFlags::PayloadCompressedZstd.bits(),
            size_payload,
            size_content,
        }
    }

    /// A whole leaf whose fragment agrees with its parent list and its payload goes out as loaded.
    #[test]
    fn a_whole_leaf_goes_out_as_loaded() {
        let payload = Bytes::from_static(&[7u8; 10]);
        let leaf = whole_leaf(zstd(10, 64), payload.clone(), 64, 0..64).unwrap();
        assert_eq!(leaf, (zstd(10, 64), payload));
    }

    /// A leaf is refused when its fragment states another content size than its parent list, when
    /// only part of it was asked for, when its payload is not the size its fragment states, or when
    /// it is uncompressed and its fragment's sizes disagree.
    #[test]
    fn a_leaf_that_cannot_go_out_whole_and_as_described_is_refused() {
        let payload = Bytes::from_static(&[7u8; 10]);
        let uncompressed = Fragment {
            flags: 0,
            size_payload: 10,
            size_content: 64,
        };
        assert!(whole_leaf(zstd(10, 63), payload.clone(), 64, 0..64).is_err());
        assert!(whole_leaf(zstd(10, 64), payload.clone(), 64, 8..64).is_err());
        assert!(whole_leaf(zstd(10, 64), payload.clone(), 64, 0..32).is_err());
        assert!(whole_leaf(zstd(11, 64), payload.clone(), 64, 0..64).is_err());
        assert!(whole_leaf(uncompressed, payload, 64, 0..64).is_err());
    }
}

mod list_checks {
    use super::*;

    /// An entry at `offset` with a distinct, non-zero hash.
    fn entry(offset: u64) -> FragmentReference {
        FragmentReference {
            hash: lore_storage::hash::hash_slice(&offset.to_le_bytes()),
            offset_content: offset,
        }
    }

    /// The entries a window reaches form one range; a window past the level reaches none.
    #[test]
    fn wanted_entries_answers_the_entries_a_window_reaches() {
        let list = [entry(0), entry(100), entry(200)];

        assert_eq!(
            wanted_entries(&list, 300, &(50..150)).expect("a valid list"),
            Some(0..2)
        );
        assert_eq!(
            wanted_entries(&list, 300, &(300..400)).expect("a valid list"),
            None
        );
    }

    /// A zero hash is a hole, which spans its window as any entry does, larger than a fragment
    /// or not.
    #[test]
    fn wanted_entries_takes_a_zero_hash_as_a_hole() {
        let list = [
            entry(0),
            FragmentReference {
                hash: Hash::default(),
                offset_content: 100,
            },
            entry(1 << 30),
        ];

        assert_eq!(
            wanted_entries(&list, (1 << 30) + 100, &(50..1000)).expect("a valid list"),
            Some(0..2)
        );
        assert_eq!(
            wanted_entries(&list, (1 << 30) + 100, &(1 << 30..(1 << 30) + 1))
                .expect("a valid list"),
            Some(2..3)
        );
    }

    /// A sublist covers exactly the window its parent's list gives it: one that starts at the
    /// parent's offset and expands to the window passes, and one that falls short fails, as do an
    /// empty sublist, a window that starts elsewhere than the parent, a reversed window and a
    /// zero-hash parent.
    #[test]
    fn sublist_coverage_requires_the_parents_window() {
        let parent = entry(100);
        let sub_list = [entry(100), entry(150)];

        sublist_coverage(&parent, &sub_list, 100, &(100..200)).expect("an exact sublist");
        let err = sublist_coverage(&parent, &sub_list, 90, &(100..200))
            .expect_err("a sublist that falls short");
        assert!(
            err.to_string().contains("expands to 90 bytes"),
            "unexpected error: {err}"
        );

        assert!(sublist_coverage(&parent, &[], 100, &(100..200)).is_err());
        let reversed = Range {
            start: 100,
            end: 50,
        };
        assert!(sublist_coverage(&parent, &sub_list, 100, &reversed).is_err());
        let err = sublist_coverage(&parent, &sub_list, 100, &(50..200))
            .expect_err("a window that starts before the parent's offset");
        assert!(
            err.to_string().contains("given the window 50..200"),
            "unexpected error: {err}"
        );
        let zero = FragmentReference {
            hash: Hash::default(),
            offset_content: 100,
        };
        assert!(sublist_coverage(&zero, &sub_list, 100, &(100..200)).is_err());
    }
}

mod check_held {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::Mutex;

    use lore_base::cancellation::Cancellation;
    use lore_base::cancellation::test_util::on_call;
    use lore_base::test_util::TempDir;
    use lore_storage::AddressNotFound;
    use lore_storage::StoreError;
    use lore_storage::local::immutable_store::ImmutableStoreSettings;
    use lore_storage::local::immutable_store::LocalImmutableStore;
    use lore_storage::options::ReadOptions;
    use lore_storage::test_util::HookedImmutableStore;
    use lore_storage::test_util::ImmutableCall;
    use lore_storage::test_util::LEAF_SIZE;
    use lore_storage::test_util::put_leaf;
    use lore_storage::test_util::put_list;

    use super::*;

    fn partition() -> Partition {
        Partition::from([0x5e; 16])
    }

    /// A local store, wrapped to keep each content call it sees, to fail each call of the kind
    /// `failing` names, and to cancel the cancellation `cancelling` holds at a load of the hash it
    /// holds, reporting `max_query_batch`.
    struct Fixture {
        _dir: TempDir,
        store: Arc<dyn ImmutableStore>,
        calls: Arc<Mutex<Vec<(ImmutableCall, Address)>>>,
        failing: Arc<Mutex<Option<ImmutableCall>>>,
        cancelling: Arc<Mutex<Option<(Hash, Cancellation)>>>,
    }

    impl Fixture {
        async fn new(max_query_batch: Option<usize>) -> Self {
            let dir = TempDir::new("lore-storage-check-held-");
            let inner = LocalImmutableStore::new(
                Some(PathBuf::from(dir.as_ref())),
                ImmutableStoreSettings::default(),
            )
            .await
            .expect("create test store");
            let calls = Arc::new(Mutex::new(Vec::new()));
            let failing = Arc::new(Mutex::new(None));
            let cancelling = Arc::new(Mutex::new(None::<(Hash, Cancellation)>));
            let (kept, fails, cancels) = (calls.clone(), failing.clone(), cancelling.clone());
            let store = HookedImmutableStore::wrap_with_query_batch(
                inner,
                max_query_batch,
                move |call, _, address| {
                    kept.lock().unwrap().push((call, address));
                    if let Some((hash, cancellation)) = &*cancels.lock().unwrap()
                        && call == ImmutableCall::Get
                        && address.hash == *hash
                    {
                        cancellation.cancel();
                    }
                    match *fails.lock().unwrap() {
                        Some(failing) if failing == call => {
                            Err(StoreError::internal("the store is unavailable"))
                        }
                        _ => Ok(()),
                    }
                },
            );
            Self {
                _dir: dir,
                store,
                calls,
                failing,
                cancelling,
            }
        }

        async fn leaf(&self, seed: u64, store: bool) -> Hash {
            put_leaf(&self.store, partition(), seed, store).await
        }

        async fn list(&self, entries: &[(Hash, u64)], size_content: u64) -> Address {
            put_list(&self.store, partition(), entries, size_content).await
        }

        /// A list of two stored leaves from `offset`, which `seed` makes distinct.
        async fn leaf_list(&self, seed: u64, offset: u64) -> Address {
            let first = self.leaf(seed, true).await;
            let second = self.leaf(seed + 1, true).await;
            self.list(
                &[(first, offset), (second, offset + LEAF_SIZE)],
                2 * LEAF_SIZE,
            )
            .await
        }

        /// Describes `address` as a fragment with `flags`, `size_payload` and `size_content`, stored
        /// without its payload.
        async fn put_described(
            &self,
            address: Address,
            flags: u32,
            size_payload: u32,
            size_content: u64,
        ) {
            self.store
                .clone()
                .put(
                    partition(),
                    address,
                    Fragment {
                        flags,
                        size_payload,
                        size_content,
                    },
                    None,
                    false,
                )
                .await
                .expect("describe a fragment");
        }

        async fn check(&self, address: Address, check: &mut HeldCheck) -> Result<(), StorageError> {
            self.calls.lock().unwrap().clear();
            check_held(
                &self.store,
                partition(),
                address,
                ReadOptions::default().with_strict_local(),
                check,
            )
            .await
        }

        /// How many calls of `kind` naming `hash` the store saw since the last check began.
        fn seen(&self, kind: ImmutableCall, hash: Hash) -> usize {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(call, address)| *call == kind && address.hash == hash)
                .count()
        }

        fn seen_any(&self, kind: ImmutableCall) -> usize {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(call, _)| *call == kind)
                .count()
        }
    }

    /// The address `err` reports as not held, which must be `AddressNotFound`.
    fn not_held(err: StorageError) -> [u8; 48] {
        match err {
            StorageError::AddressNotFound(found) => found.address,
            err => panic!("expected AddressNotFound, got {err:?}"),
        }
    }

    fn missing(hash: Hash) -> [u8; 48] {
        AddressNotFound::from(Address::zero_context_hash(hash)).address
    }

    /// A list naming a leaf the store lacks is not held, and the leaf it lacks is the one named.
    #[tokio::test]
    async fn a_list_naming_a_leaf_the_store_lacks_is_not_held() {
        let fixture = Fixture::new(None).await;
        let held = fixture.leaf(1, true).await;
        let lacking = fixture.leaf(2, false).await;
        let root = fixture
            .list(&[(held, 0), (lacking, LEAF_SIZE)], 2 * LEAF_SIZE)
            .await;

        let err = fixture
            .check(root, &mut HeldCheck::default())
            .await
            .expect_err("a leaf is missing");
        assert_eq!(not_held(err), missing(lacking));
    }

    /// A content whose address names nothing stored is not held.
    #[tokio::test]
    async fn a_root_the_store_lacks_is_not_held() {
        let fixture = Fixture::new(None).await;
        let lacking = fixture.leaf(1, false).await;

        let err = fixture
            .check(
                Address::zero_context_hash(lacking),
                &mut HeldCheck::default(),
            )
            .await
            .expect_err("the root is missing");
        assert_eq!(not_held(err), missing(lacking));
    }

    /// A tree of lists is held where every list and leaf is, and a check of it loads each list
    /// once, reads no leaf, describes each list below the root once, and describes or asks for each
    /// leaf once.
    #[tokio::test]
    async fn a_nested_tree_is_held_and_no_leaf_is_read() {
        let fixture = Fixture::new(None).await;
        let first = fixture.leaf_list(10, 0).await;
        let second = fixture.leaf_list(20, 2 * LEAF_SIZE).await;
        let root = fixture
            .list(
                &[(first.hash, 0), (second.hash, 2 * LEAF_SIZE)],
                4 * LEAF_SIZE,
            )
            .await;

        fixture
            .check(root, &mut HeldCheck::default())
            .await
            .expect("every fragment is held");
        for list in [root, first, second] {
            assert_eq!(fixture.seen(ImmutableCall::Get, list.hash), 1);
        }
        assert_eq!(fixture.seen_any(ImmutableCall::Get), 3);
        for list in [first, second] {
            assert_eq!(fixture.seen(ImmutableCall::GetMetadata, list.hash), 1);
        }
        for seed in [10, 11, 20, 21] {
            let leaf = fixture.leaf(seed, false).await;
            let described = fixture.seen(ImmutableCall::GetMetadata, leaf);
            assert_eq!(described + fixture.seen(ImmutableCall::Query, leaf), 1);
        }
    }

    /// A list of lists whose first sublist the store lacks is not held, and names that sublist.
    #[tokio::test]
    async fn a_list_of_lists_lacking_its_first_sublist_is_not_held() {
        let fixture = Fixture::new(None).await;
        let lacking = fixture.leaf(30, false).await;
        let second = fixture.leaf_list(20, 2 * LEAF_SIZE).await;
        let root = fixture
            .list(&[(lacking, 0), (second.hash, 2 * LEAF_SIZE)], 4 * LEAF_SIZE)
            .await;

        let err = fixture
            .check(root, &mut HeldCheck::default())
            .await
            .expect_err("the first sublist is missing");
        assert_eq!(not_held(err), missing(lacking));
    }

    /// A sublist the store lacks, or one lacking a leaf, makes the tree not held.
    #[tokio::test]
    async fn a_nested_tree_lacking_a_list_or_a_leaf_is_not_held() {
        let fixture = Fixture::new(None).await;
        let first = fixture.leaf_list(10, 0).await;
        let lacking = fixture.leaf(30, false).await;
        let without_list = fixture
            .list(&[(first.hash, 0), (lacking, 2 * LEAF_SIZE)], 4 * LEAF_SIZE)
            .await;
        let err = fixture
            .check(without_list, &mut HeldCheck::default())
            .await
            .expect_err("a sublist is missing");
        assert_eq!(not_held(err), missing(lacking));

        let held = fixture.leaf(40, true).await;
        let short = fixture
            .list(
                &[(held, 2 * LEAF_SIZE), (lacking, 3 * LEAF_SIZE)],
                2 * LEAF_SIZE,
            )
            .await;
        let without_leaf = fixture
            .list(
                &[(first.hash, 0), (short.hash, 2 * LEAF_SIZE)],
                4 * LEAF_SIZE,
            )
            .await;
        let err = fixture
            .check(without_leaf, &mut HeldCheck::default())
            .await
            .expect_err("a leaf of a sublist is missing");
        assert_eq!(not_held(err), missing(lacking));
    }

    /// A list declaring far more content than any process holds, its range a hole or holes beside
    /// a leaf, is held without asking for its holes.
    #[tokio::test]
    async fn a_list_of_holes_declaring_a_huge_size_is_held() {
        let fixture = Fixture::new(None).await;
        let only_hole = fixture.list(&[(Hash::default(), 0)], 1 << 62).await;
        fixture
            .check(only_hole, &mut HeldCheck::default())
            .await
            .expect("a hole names no fragment");
        assert_eq!(fixture.seen_any(ImmutableCall::Query), 0);

        let leaf = fixture.leaf(1, true).await;
        let beside = fixture
            .list(
                &[
                    (Hash::default(), 0),
                    (leaf, 1 << 61),
                    (Hash::default(), (1 << 61) + LEAF_SIZE),
                ],
                1 << 62,
            )
            .await;
        fixture
            .check(beside, &mut HeldCheck::default())
            .await
            .expect("the leaf beside the holes is held");
        assert_eq!(fixture.seen_any(ImmutableCall::Query), 1);
    }

    /// The leaves of a list are asked for in batches no larger than the store takes.
    #[tokio::test]
    async fn leaves_are_asked_for_in_batches_the_store_takes() {
        let fixture = Fixture::new(Some(3)).await;
        let mut entries = Vec::new();
        for seed in 0..10 {
            entries.push((fixture.leaf(seed, true).await, seed * LEAF_SIZE));
        }
        let root = fixture.list(&entries, 10 * LEAF_SIZE).await;
        fixture
            .check(root, &mut HeldCheck::default())
            .await
            .expect("every leaf is held");
        assert_eq!(fixture.seen_any(ImmutableCall::Query), 9);

        let lacking = fixture.leaf(100, false).await;
        entries[8].0 = lacking;
        let root = fixture.list(&entries, 10 * LEAF_SIZE).await;
        let err = fixture
            .check(root, &mut HeldCheck::default())
            .await
            .expect_err("a leaf in the last batch is missing");
        assert_eq!(not_held(err), missing(lacking));
    }

    /// A list verified for one content is not walked again for another naming it, and is still
    /// checked against the window each entry naming it gives it.
    #[tokio::test]
    async fn a_list_shared_between_contents_is_walked_once() {
        let fixture = Fixture::new(None).await;
        let shared = fixture.leaf_list(10, 0).await;
        let first_tail = fixture.leaf_list(20, 2 * LEAF_SIZE).await;
        let second_tail = fixture.leaf_list(30, 4 * LEAF_SIZE).await;
        let first = fixture
            .list(
                &[(shared.hash, 0), (first_tail.hash, 2 * LEAF_SIZE)],
                4 * LEAF_SIZE,
            )
            .await;
        let second = fixture
            .list(
                &[
                    (shared.hash, 0),
                    (first_tail.hash, 2 * LEAF_SIZE),
                    (second_tail.hash, 4 * LEAF_SIZE),
                ],
                6 * LEAF_SIZE,
            )
            .await;
        let mut check = HeldCheck::default();
        fixture.check(first, &mut check).await.expect("held");
        fixture.check(second, &mut check).await.expect("held");
        assert_eq!(fixture.seen(ImmutableCall::Get, shared.hash), 0);
        assert_eq!(fixture.seen(ImmutableCall::Get, first_tail.hash), 0);
        assert_eq!(fixture.seen(ImmutableCall::Get, second_tail.hash), 1);
        fixture.check(first, &mut check).await.expect("held");
        assert_eq!(fixture.seen_any(ImmutableCall::Get), 0);

        let narrower = fixture
            .list(
                &[(shared.hash, 0), (first_tail.hash, LEAF_SIZE)],
                3 * LEAF_SIZE,
            )
            .await;
        let err = fixture
            .check(narrower, &mut check)
            .await
            .expect_err("the shared list is wider than its entry");
        assert!(err.is_invalid_arguments(), "{err:?}");
    }

    /// A tree as deep as a read walks is held, and one a level deeper is refused.
    #[tokio::test]
    async fn a_tree_deeper_than_a_read_walks_is_refused() {
        let fixture = Fixture::new(None).await;
        let mut top = fixture.leaf_list(0, 0).await;
        let mut size = 2 * LEAF_SIZE;
        for level in 1..=MAX_FRAGMENT_TREE_DEPTH as u64 {
            let beside = fixture.leaf_list(level * 10, size).await;
            top = fixture
                .list(&[(top.hash, 0), (beside.hash, size)], size + 2 * LEAF_SIZE)
                .await;
            size += 2 * LEAF_SIZE;
        }
        fixture
            .check(top, &mut HeldCheck::default())
            .await
            .expect("a tree a read walks is held");

        let beside = fixture.leaf_list(1000, size).await;
        let deeper = fixture
            .list(&[(top.hash, 0), (beside.hash, size)], size + 2 * LEAF_SIZE)
            .await;
        let err = fixture
            .check(deeper, &mut HeldCheck::default())
            .await
            .expect_err("one level deeper than a read walks");
        assert!(err.is_invalid_arguments(), "{err:?}");
    }

    /// A list verified for one content is checked by its height where another content names it
    /// deeper: within the depth a read walks it is held without being read again, and a level
    /// deeper it is refused.
    #[tokio::test]
    async fn a_verified_list_named_deeper_is_checked_by_its_height() {
        let fixture = Fixture::new(None).await;
        let mut shared = fixture.leaf_list(0, 0).await;
        for _ in 1..5 {
            shared = fixture.list(&[(shared.hash, 0)], 2 * LEAF_SIZE).await;
        }
        let mut within = shared;
        for _ in 0..MAX_FRAGMENT_TREE_DEPTH - 4 {
            within = fixture.list(&[(within.hash, 0)], 2 * LEAF_SIZE).await;
        }
        let deeper = fixture.list(&[(within.hash, 0)], 2 * LEAF_SIZE).await;
        let mut check = HeldCheck::default();
        fixture.check(shared, &mut check).await.expect("held");
        fixture
            .check(within, &mut check)
            .await
            .expect("a tree a read walks is held");
        assert_eq!(fixture.seen(ImmutableCall::Get, shared.hash), 0);
        let err = fixture
            .check(deeper, &mut check)
            .await
            .expect_err("one level deeper than a read walks");
        assert!(err.is_invalid_arguments(), "{err:?}");
    }

    /// A leaf among the fragment lists of a list is refused without being read.
    #[tokio::test]
    async fn a_leaf_among_lists_is_refused_unread() {
        let fixture = Fixture::new(None).await;
        let list = fixture.leaf_list(10, 0).await;
        let leaf = fixture.leaf(20, true).await;
        let root = fixture
            .list(&[(list.hash, 0), (leaf, 2 * LEAF_SIZE)], 3 * LEAF_SIZE)
            .await;

        let err = fixture
            .check(root, &mut HeldCheck::default())
            .await
            .expect_err("a leaf among lists");
        assert!(err.is_invalid_arguments(), "{err:?}");
        assert_eq!(fixture.seen(ImmutableCall::Get, leaf), 0);
    }

    /// A sublist whose content differs from the window its entry gives it is refused.
    #[tokio::test]
    async fn a_sublist_wider_or_narrower_than_its_entry_is_refused() {
        for size_content in [3 * LEAF_SIZE, 5 * LEAF_SIZE] {
            let fixture = Fixture::new(None).await;
            let first = fixture.leaf_list(10, 0).await;
            let second = fixture.leaf_list(20, 2 * LEAF_SIZE).await;
            let root = fixture
                .list(
                    &[(first.hash, 0), (second.hash, 2 * LEAF_SIZE)],
                    size_content,
                )
                .await;
            let err = fixture
                .check(root, &mut HeldCheck::default())
                .await
                .expect_err("the last sublist does not fill its window");
            assert!(err.is_invalid_arguments(), "{size_content}: {err:?}");
        }
    }

    /// A list of leaves holding an entry wider than a fragment is refused, as a read refuses it.
    #[tokio::test]
    async fn a_leaf_entry_wider_than_a_fragment_is_refused() {
        let fixture = Fixture::new(None).await;
        let first = fixture.leaf(1, true).await;
        let second = fixture.leaf(2, true).await;
        let wide = lore_storage::FRAGMENT_SIZE_THRESHOLD as u64 + 1;
        let root = fixture
            .list(&[(first, 0), (second, wide)], wide + LEAF_SIZE)
            .await;

        let err = fixture
            .check(root, &mut HeldCheck::default())
            .await
            .expect_err("an entry wider than a leaf");
        assert!(err.is_invalid_arguments(), "{err:?}");
    }

    /// A list of one entry, which a read accepts and an older writer stored, is held, and a list
    /// whose offsets are out of order, which a read refuses, is refused.
    #[tokio::test]
    async fn a_list_is_checked_as_a_read_checks_it() {
        let fixture = Fixture::new(None).await;
        let leaf = fixture.leaf(1, true).await;
        let single = fixture.list(&[(leaf, 0)], LEAF_SIZE).await;
        fixture
            .check(single, &mut HeldCheck::default())
            .await
            .expect("a list of one entry");

        let other = fixture.leaf(2, true).await;
        let unordered = fixture
            .list(&[(leaf, LEAF_SIZE), (other, 0)], 2 * LEAF_SIZE)
            .await;
        let err = fixture
            .check(unordered, &mut HeldCheck::default())
            .await
            .expect_err("offsets out of order");
        assert!(err.is_invalid_arguments(), "{err:?}");
    }

    /// A store failing to describe, load or ask for a fragment fails the check with its error, which
    /// is neither absence nor a refused list.
    #[tokio::test]
    async fn a_store_failure_is_reported_as_it_fails() {
        let fixture = Fixture::new(None).await;
        let first = fixture.leaf_list(10, 0).await;
        let second = fixture.leaf_list(20, 2 * LEAF_SIZE).await;
        let root = fixture
            .list(
                &[(first.hash, 0), (second.hash, 2 * LEAF_SIZE)],
                4 * LEAF_SIZE,
            )
            .await;
        for call in [
            ImmutableCall::GetMetadata,
            ImmutableCall::Get,
            ImmutableCall::Query,
        ] {
            *fixture.failing.lock().unwrap() = Some(call);
            let err = fixture
                .check(root, &mut HeldCheck::default())
                .await
                .expect_err("the store fails");
            assert!(err.is_internal(), "{call:?}: {err:?}");
        }
    }

    /// A fragment list the store describes but holds no payload for is not held, and is named.
    #[tokio::test]
    async fn a_list_whose_payload_is_gone_is_not_held() {
        let fixture = Fixture::new(None).await;
        let root = fixture.leaf_list(10, 0).await;
        let gone = Address::zero_context_hash(Hash::from([0x6a; 32]));
        let size_payload = 2 * size_of::<FragmentReference>() as u32;
        fixture
            .put_described(
                gone,
                FragmentFlags::PayloadFragmented.bits(),
                size_payload,
                2 * LEAF_SIZE,
            )
            .await;
        let parent = fixture
            .list(&[(root.hash, 0), (gone.hash, 2 * LEAF_SIZE)], 4 * LEAF_SIZE)
            .await;

        for (address, lacking) in [(gone, gone), (parent, gone)] {
            let err = fixture
                .check(address, &mut HeldCheck::default())
                .await
                .expect_err("the payload of a list is gone");
            assert_eq!(not_held(err), missing(lacking.hash));
        }
    }

    /// A leaf content the store describes but holds no payload for is not held.
    #[tokio::test]
    async fn a_leaf_root_whose_payload_is_gone_is_not_held() {
        let fixture = Fixture::new(None).await;
        let gone = Address::zero_context_hash(fixture.leaf(1, false).await);
        fixture
            .put_described(gone, 0, LEAF_SIZE as u32, LEAF_SIZE)
            .await;

        let err = fixture
            .check(gone, &mut HeldCheck::default())
            .await
            .expect_err("the payload of the leaf is gone");
        assert_eq!(not_held(err), missing(gone.hash));
    }

    /// A leaf content a store describes as durably stored, as a remote store describes what it
    /// holds, is held without its payload stored locally.
    #[tokio::test]
    async fn a_leaf_root_stored_durably_is_held() {
        let dir = TempDir::new("lore-storage-check-held-durable-");
        let store: Arc<dyn ImmutableStore> = LocalImmutableStore::new(
            Some(PathBuf::from(dir.as_ref())),
            ImmutableStoreSettings {
                implicit_durable_stored: true,
                ..ImmutableStoreSettings::default()
            },
        )
        .await
        .expect("create test store");
        let leaf = Address::zero_context_hash(put_leaf(&store, partition(), 1, false).await);
        store
            .clone()
            .put(
                partition(),
                leaf,
                Fragment {
                    flags: 0,
                    size_payload: LEAF_SIZE as u32,
                    size_content: LEAF_SIZE,
                },
                None,
                false,
            )
            .await
            .expect("describe a leaf");

        check_held(
            &store,
            partition(),
            leaf,
            ReadOptions::default().with_strict_local(),
            &mut HeldCheck::default(),
        )
        .await
        .expect("a leaf stored durably");
    }

    /// A check cancelled after it has loaded the root list stops with `Cancelled` before it loads
    /// another list.
    #[tokio::test]
    async fn a_cancelled_check_stops_part_way() {
        let fixture = Fixture::new(None).await;
        let first = fixture.leaf_list(10, 0).await;
        let second = fixture.leaf_list(20, 2 * LEAF_SIZE).await;
        let root = fixture
            .list(
                &[(first.hash, 0), (second.hash, 2 * LEAF_SIZE)],
                4 * LEAF_SIZE,
            )
            .await;
        let cancellation = Cancellation::new();
        *fixture.cancelling.lock().unwrap() = Some((root.hash, cancellation.clone()));

        let err = on_call(
            &cancellation,
            fixture.check(root, &mut HeldCheck::default()),
        )
        .await
        .expect_err("the check is cancelled");
        assert!(err.is_cancelled(), "{err:?}");
        assert_eq!(fixture.seen(ImmutableCall::Get, root.hash), 1);
        assert_eq!(fixture.seen_any(ImmutableCall::Get), 1);
    }

    /// A leaf content is held where the store describes it, and is not read.
    #[tokio::test]
    async fn a_leaf_root_is_held_unread() {
        let fixture = Fixture::new(None).await;
        let leaf = fixture.leaf(1, true).await;
        fixture
            .check(Address::zero_context_hash(leaf), &mut HeldCheck::default())
            .await
            .expect("a stored leaf");
        assert_eq!(fixture.seen_any(ImmutableCall::Get), 0);
    }
}
