// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use lore_base::test_util::TempDir;
use lore_storage::CallerBuffer;
use lore_storage::fs_util::RETRY_LIMIT;
use lore_storage::packstore::PackStore;
use lore_storage::packstore::PackfileSize;
use lore_storage::test_util::PausePoint;
use lore_storage::test_util::fail_directory_stats;
use lore_storage::test_util::fail_packfile_opens;
use lore_storage::test_util::fail_packfile_opens_transiently;
use lore_storage::test_util::fail_packfile_stats;
use lore_storage::test_util::fail_packfile_syncs;
use lore_storage::test_util::fail_packfile_writes;
use lore_storage::test_util::hold_packfile_write;
use lore_storage::test_util::limit_packfile_size;
use lore_storage::test_util::pause_at;

use crate::store_fixture::io_error_kind;
use crate::store_fixture::wait_until;

fn payload(byte: u8) -> Bytes {
    Bytes::from(vec![byte; 64])
}

/// A write goes to the lowest-numbered packfile that takes writes, so that writes fill low
/// packfiles first: reopened with packfiles 1 and 2, the store writes to packfile 1.
#[tokio::test]
async fn a_write_goes_to_the_lowest_writeable_packfile() {
    let dir = TempDir::new("packstore-lowest-");
    {
        let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
        assert_eq!(packstore.store(payload(1)).await.unwrap().id, 1);
        packstore.stop_writes(&[1]).await.unwrap();
        assert_eq!(packstore.store(payload(2)).await.unwrap().id, 2);
    }

    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    for byte in 3..8 {
        assert_eq!(packstore.store(payload(byte)).await.unwrap().id, 1);
    }
}

/// A packfile whose metadata cannot be read as the packfiles load, as after a transient I/O
/// error, fails the load rather than being left out. Left out, packfile 2 would be taken for one
/// never written, as packfile 1 takes writes and no other is opened, and every payload in it for
/// lost. The next load reads both.
#[tokio::test]
async fn a_failed_packfile_stat_fails_the_load_rather_than_dropping_the_packfile() {
    let dir = TempDir::new("packstore-stat-");
    {
        let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
        packstore.store(payload(1)).await.unwrap();
        packstore.stop_writes(&[1]).await.unwrap();
        assert_eq!(packstore.store(payload(2)).await.unwrap().id, 2);
    }

    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    fail_packfile_stats(1);
    assert!(packstore.sizes().await.is_err());
    assert_eq!(packstore.sizes().await.unwrap(), vec![64, 64]);
}

/// A packstore directory that cannot be stat'ed as the packfiles load fails the load, with the
/// error the stat met, rather than being taken for one missing and created. The next load reads
/// the packfiles.
#[tokio::test]
async fn a_failed_directory_stat_fails_the_load() {
    let dir = TempDir::new("packstore-dir-stat-");
    {
        let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
        packstore.store(payload(1)).await.unwrap();
    }

    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    fail_directory_stats(1);
    assert!(packstore.sizes().await.is_err());
    assert_eq!(packstore.sizes().await.unwrap(), vec![64]);
}

/// A packstore on disk whose directory is missing loads as holding no packfile, and creates neither
/// the directory nor a packfile until its first store. Once loaded it reads the directory no more,
/// whatever it is asked, until it is released, after which it reads it again.
#[tokio::test]
async fn a_packstore_without_a_directory_creates_it_at_its_first_store() {
    let dir = TempDir::new("packstore-first-store-");
    let packstore = PackStore::new(Some(dir.child("group")), 1, None);
    packstore.resume().await.unwrap();
    fail_directory_stats(1);
    assert_eq!(packstore.sizes().await.unwrap(), Vec::<usize>::new());
    assert_eq!(packstore.total_size().await.unwrap(), 0);
    fail_directory_stats(0);
    assert!(!dir.child("group").exists());

    assert_eq!(packstore.store(payload(1)).await.unwrap().id, 1);
    assert!(dir.child("group").join("pack").join("1").is_file());

    assert!(packstore.release_files());
    fail_directory_stats(1);
    let error = packstore.sizes().await.unwrap_err();
    assert!(error.is_internal());
    assert_eq!(io_error_kind(&error), Some(std::io::ErrorKind::Other));
    assert_eq!(packstore.sizes().await.unwrap(), vec![64]);
}

/// A store that opens a packfile after the last, into a packstore holding packfiles whose
/// directory has been moved aside, fails and creates neither the directory nor a packfile, which
/// would have a later load take the packfiles moved aside for lost. Once the directory is back, the
/// next store opens that packfile beside packfile 1. Unix only: Windows refuses to move a
/// directory that holds an open packfile, so the case cannot arise there.
#[cfg(unix)]
#[tokio::test]
async fn a_store_after_the_directory_moved_aside_creates_no_directory() {
    let dir = TempDir::new("packstore-moved-aside-");
    let packstore = PackStore::new(Some(dir.child("group")), 1, None);
    assert_eq!(packstore.store(payload(1)).await.unwrap().id, 1);
    let pack = dir.child("group").join("pack");
    std::fs::rename(&pack, dir.child("away")).unwrap();
    packstore.stop_writes(&[1]).await.unwrap();
    let error = packstore.store(payload(2)).await.unwrap_err();
    assert!(error.is_internal());
    assert_eq!(io_error_kind(&error), Some(std::io::ErrorKind::NotFound));
    assert!(!pack.exists());

    std::fs::rename(dir.child("away"), &pack).unwrap();
    assert_eq!(packstore.store(payload(3)).await.unwrap().id, 2);
    assert_eq!(packstore.load(1, 0, 64).await.unwrap(), payload(1));
}

/// The first store into a packstore whose directory is missing fails where its first packfile
/// cannot be opened, and leaves the next store to open it.
#[tokio::test]
async fn a_first_store_that_cannot_open_its_packfile_leaves_the_next_to_open_it() {
    let dir = TempDir::new("packstore-first-open-");
    let packstore = PackStore::new(Some(dir.child("group")), 1, None);
    fail_packfile_opens(1);
    let error = packstore.store(payload(1)).await.unwrap_err();
    assert!(error.is_internal());
    assert_eq!(io_error_kind(&error), Some(std::io::ErrorKind::Other));
    fail_packfile_opens(0);
    assert_eq!(packstore.store(payload(2)).await.unwrap().id, 1);
    assert_eq!(packstore.sizes().await.unwrap(), vec![64]);
}

/// The first store into a packstore that holds nothing fails with the error the creation of its
/// directory met, where the directory cannot be created. The next store, once it can be, creates
/// it and opens its first packfile.
///
/// The directory cannot be created because `index`, above the group directory, is a symbolic link
/// to nothing, which the packstore is not told of, as a store tells the packstores of its groups,
/// see [`PackStore::set_index_linked`]. Unix only, since creating a symbolic link on Windows takes
/// a privilege the tests may not hold.
#[cfg(unix)]
#[tokio::test]
async fn a_first_store_whose_directory_cannot_be_created_fails_with_the_creation_error() {
    let dir = TempDir::new("packstore-first-create-");
    std::os::unix::fs::symlink(dir.child("target"), dir.child("index")).unwrap();
    let packstore = PackStore::new(Some(dir.child("index").join("group")), 1, None);
    let error = packstore.store(payload(1)).await.unwrap_err();
    assert!(error.is_internal());
    assert_eq!(
        io_error_kind(&error),
        Some(std::io::ErrorKind::AlreadyExists)
    );
    assert!(!dir.child("target").exists());

    std::fs::create_dir(dir.child("target")).unwrap();
    assert_eq!(packstore.store(payload(2)).await.unwrap().id, 1);
    assert!(
        dir.child("target")
            .join("group")
            .join("pack")
            .join("1")
            .is_file()
    );
}

/// A packstore whose directory held nothing reads the directory again once its files are
/// released, and finds the packfiles there by then.
#[tokio::test]
async fn a_packstore_that_holds_nothing_reads_its_directory_again_once_released() {
    let dir = TempDir::new("packstore-nothing-released-");
    let packstore = PackStore::new(Some(dir.child("group")), 1, None);
    packstore.resume().await.unwrap();
    assert_eq!(packstore.sizes().await.unwrap(), Vec::<usize>::new());
    {
        let other = PackStore::new(Some(dir.child("group")), 1, None);
        assert_eq!(other.store(payload(1)).await.unwrap().id, 1);
        other.flush_all(false).await.unwrap();
    }
    assert_eq!(packstore.sizes().await.unwrap(), Vec::<usize>::new());

    assert!(packstore.release_files());
    assert_eq!(packstore.sizes().await.unwrap(), vec![64]);
    assert_eq!(packstore.load(1, 0, 64).await.unwrap(), payload(1));
}

/// A packstore whose directory held nothing reads the directory again once it is forgotten, as a
/// store does when another process wrote it, and finds the packfiles there by then.
#[tokio::test]
async fn a_packstore_that_holds_nothing_reads_its_directory_again_once_forgotten() {
    let dir = TempDir::new("packstore-nothing-forgotten-");
    let packstore = PackStore::new(Some(dir.child("group")), 1, None);
    packstore.resume().await.unwrap();
    assert_eq!(packstore.sizes().await.unwrap(), Vec::<usize>::new());
    {
        let other = PackStore::new(Some(dir.child("group")), 1, None);
        assert_eq!(other.store(payload(1)).await.unwrap().id, 1);
        other.flush_all(false).await.unwrap();
    }

    packstore.forget().await;
    assert_eq!(packstore.sizes().await.unwrap(), vec![64]);
    assert_eq!(packstore.load(1, 0, 64).await.unwrap(), payload(1));
}

/// A packfile closed holding a write no sync covered is no longer reported unsettled once the
/// packstore's directory is gone: the load that finds nothing there drops it, as a load that
/// finds no packfile does.
#[tokio::test]
async fn a_load_that_finds_nothing_drops_the_released_packfiles() {
    let dir = TempDir::new("packstore-nothing-released-dropped-");
    let packstore = PackStore::new(Some(dir.child("group")), 1, None);
    assert_eq!(packstore.store(payload(1)).await.unwrap().id, 1);
    assert!(packstore.release_files());
    std::fs::rename(dir.child("group"), dir.child("away")).unwrap();

    packstore.resume().await.unwrap();
    let mut sizes = [PackfileSize::default(); 4];
    assert_eq!(packstore.unsettled_sizes(&mut sizes).await, Some(0));
}

/// A read of a packfile from a packstore whose directory held nothing loads it as a packstore
/// whose directory holds packfiles: the directory is created and packfile 1 opened empty, and the
/// read fails, as for a packfile shorter than the payload.
#[tokio::test]
async fn a_read_from_a_packstore_that_holds_nothing_creates_its_first_packfile() {
    let dir = TempDir::new("packstore-read-nothing-");
    let packstore = PackStore::new(Some(dir.child("group")), 1, None);
    packstore.resume().await.unwrap();
    assert!(!dir.child("group").exists());

    let error = packstore.load(1, 0, 64).await.unwrap_err();
    assert!(error.is_internal());
    assert_eq!(
        io_error_kind(&error),
        Some(std::io::ErrorKind::UnexpectedEof)
    );
    assert_eq!(packstore.sizes().await.unwrap(), vec![0]);
    assert!(dir.child("group").join("pack").join("1").is_file());
}

/// An obliterate in a packstore whose directory held nothing loads it as a packstore whose
/// directory holds packfiles, and writes its zeros into packfile 1, opened empty.
#[tokio::test]
async fn an_obliterate_in_a_packstore_that_holds_nothing_zeroes_its_first_packfile() {
    let dir = TempDir::new("packstore-obliterate-nothing-");
    let packstore = PackStore::new(Some(dir.child("group")), 1, None);
    packstore.resume().await.unwrap();

    packstore.obliterate(1, 64, 64).await.unwrap();
    let packfile = std::fs::read(dir.child("group").join("pack").join("1")).unwrap();
    assert_eq!(packfile.len(), 128);
    assert!(packfile.iter().all(|byte| *byte == 0));
}

/// A packstore whose directory is a symbolic link to nothing is not taken for one that holds
/// nothing: its load tries to create the directory, and fails. Unix only, since creating a
/// symbolic link on Windows takes a privilege the tests may not hold.
#[cfg(unix)]
#[tokio::test]
async fn a_packstore_behind_a_dangling_link_fails_to_load() {
    let dir = TempDir::new("packstore-dangling-");
    std::fs::create_dir(dir.child("group")).unwrap();
    std::os::unix::fs::symlink(dir.child("target"), dir.child("group").join("pack")).unwrap();
    let packstore = PackStore::new(Some(dir.child("group")), 1, None);
    let error = packstore.resume().await.unwrap_err();
    assert!(error.is_internal());
    assert_eq!(
        io_error_kind(&error),
        Some(std::io::ErrorKind::AlreadyExists)
    );
    let error = packstore.store(payload(1)).await.unwrap_err();
    assert!(error.is_internal());
    assert_eq!(
        io_error_kind(&error),
        Some(std::io::ErrorKind::AlreadyExists)
    );
    assert!(!dir.child("target").exists());
}

/// A packstore whose group directory is a symbolic link is not taken for one that holds nothing
/// where nothing is found at its directory: its load creates the directory through the link, and
/// fails while the link's target is away. Unix only, since creating a symbolic link on Windows
/// takes a privilege the tests may not hold.
#[cfg(unix)]
#[tokio::test]
async fn a_packstore_below_a_linked_group_directory_creates_its_directory_at_load() {
    let dir = TempDir::new("packstore-linked-group-");
    std::os::unix::fs::symlink(dir.child("target"), dir.child("group")).unwrap();
    let packstore = PackStore::new(Some(dir.child("group")), 1, None);
    let error = packstore.resume().await.unwrap_err();
    assert!(error.is_internal());
    assert_eq!(
        io_error_kind(&error),
        Some(std::io::ErrorKind::AlreadyExists)
    );
    assert!(!dir.child("target").exists());

    std::fs::create_dir(dir.child("target")).unwrap();
    packstore.resume().await.unwrap();
    assert!(dir.child("target").join("pack").join("1").is_file());
    assert_eq!(packstore.sizes().await.unwrap(), vec![0]);
}

/// Opening the next packfile when one fills can fail, as when no descriptor is left, which leaves
/// none taking writes. The next write opens one, rather than every write failing until the store
/// is reopened.
#[tokio::test]
async fn a_write_after_a_failed_packfile_open_opens_one() {
    let dir = TempDir::new("packstore-refill-");
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    limit_packfile_size(100);
    assert_eq!(packstore.store(payload(1)).await.unwrap().id, 1);
    fail_packfile_opens(1);
    // Filling packfile 1 takes it off writes, and opening packfile 2 in its place fails.
    assert_eq!(packstore.store(payload(2)).await.unwrap().id, 1);

    assert_eq!(packstore.store(payload(3)).await.unwrap().id, 2);
    limit_packfile_size(0);
}

/// An open of a packfile that fails transiently, as on Windows while another handle holds the
/// file without sharing writes, is tried again, so the load of the packfiles that a read makes
/// succeeds rather than failing the read.
#[tokio::test]
async fn a_read_after_a_transiently_failed_packfile_open_loads_the_payload() {
    let dir = TempDir::new("packstore-open-transient-");
    {
        let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
        assert_eq!(packstore.store(payload(1)).await.unwrap().id, 1);
    }

    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    fail_packfile_opens_transiently(2);
    assert_eq!(packstore.load(1, 0, 64).await.unwrap(), payload(1));
}

/// An open of a packfile that fails transiently is tried once inline and then as many times as
/// the retry limit allows: a read loads the packfiles while the last attempt succeeds, and fails
/// once every attempt has failed.
#[tokio::test(start_paused = true)]
async fn a_packfile_open_is_tried_again_up_to_the_retry_limit() {
    let dir = TempDir::new("packstore-open-transient-limit-");
    {
        let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
        assert_eq!(packstore.store(payload(1)).await.unwrap().id, 1);
    }

    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    fail_packfile_opens_transiently(RETRY_LIMIT + 2);
    assert!(packstore.load(1, 0, 64).await.unwrap_err().is_internal());
    fail_packfile_opens_transiently(RETRY_LIMIT + 1);
    assert_eq!(packstore.load(1, 0, 64).await.unwrap(), payload(1));
}

/// An open of a packfile that fails other than transiently is not tried again: the read that
/// loads the packfiles fails, and a later read loads them.
#[tokio::test]
async fn a_read_after_a_failed_packfile_open_fails_and_the_next_loads_the_payload() {
    let dir = TempDir::new("packstore-open-failed-");
    {
        let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
        assert_eq!(packstore.store(payload(1)).await.unwrap().id, 1);
    }

    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    fail_packfile_opens(1);
    assert!(packstore.load(1, 0, 64).await.unwrap_err().is_internal());
    assert_eq!(packstore.load(1, 0, 64).await.unwrap(), payload(1));
}

/// A packfile another handle holds open without sharing writes, as a virus scanner or a search
/// indexer does, loads once that handle lets go after the first open failed, rather than failing
/// the read that loads it.
#[cfg(target_family = "windows")]
#[tokio::test]
async fn a_read_of_a_packfile_another_handle_holds_loads_once_it_lets_go() {
    use std::os::windows::fs::OpenOptionsExt;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    use lore_storage::test_util::on_transient_packfile_open_failure;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
    let dir = TempDir::new("packstore-open-shared-");
    {
        let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
        assert_eq!(packstore.store(payload(1)).await.unwrap().id, 1);
    }
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(dir.join("pack").join("1"))
        .expect("hold the packfile");
    let let_go = Arc::new(AtomicBool::new(false));
    let letting_go = Arc::clone(&let_go);
    on_transient_packfile_open_failure(move || {
        drop(held);
        letting_go.store(true, Ordering::Release);
    });

    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    let loaded = tokio::time::timeout(Duration::from_secs(60), packstore.load(1, 0, 64))
        .await
        .expect("the load ends once the handle lets go");
    assert!(
        let_go.load(Ordering::Acquire),
        "the first open fails while the handle holds it"
    );
    assert_eq!(loaded.unwrap(), payload(1));
}

/// Truncating a packfile discards every empty packfile at the end, keeping the minimum count
/// open to writes: truncating packfile 3 discards packfiles 2 to 4, and as packfile 1 takes no
/// writes, a new packfile 2 opens in their place.
#[tokio::test]
async fn truncate_discards_the_empty_packfiles_at_the_end() {
    let dir = TempDir::new("packstore-truncate-");
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    packstore.store(payload(1)).await.unwrap();
    packstore.stop_writes(&[1]).await.unwrap();
    packstore.stop_writes(&[2]).await.unwrap();
    assert_eq!(packstore.store(payload(2)).await.unwrap().id, 3);
    packstore.stop_writes(&[3]).await.unwrap();
    assert_eq!(packstore.sizes().await.unwrap(), vec![64, 0, 64, 0]);

    packstore.truncate(3, ()).await.unwrap();

    assert_eq!(packstore.sizes().await.unwrap(), vec![64, 0]);
    assert_eq!(packstore.store(payload(3)).await.unwrap().id, 2);
}

/// A packfile that stopped taking writes takes them again once restarted. Restarting an id that
/// names no packfile does nothing.
#[tokio::test]
async fn a_restarted_packfile_takes_writes_again() {
    let dir = TempDir::new("packstore-restart-");
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    packstore.store(payload(1)).await.unwrap();
    packstore.stop_writes(&[1]).await.unwrap();

    packstore.restart_writes(&[0, 1, 9]).await;

    assert_eq!(packstore.store(payload(2)).await.unwrap().id, 1);
    assert_eq!(packstore.sizes().await.unwrap().len(), 1);
}

/// Restarting packfiles discards the empty packfile opened when they stopped taking writes.
#[tokio::test]
async fn restarting_discards_the_empty_packfile_at_the_end() {
    let dir = TempDir::new("packstore-restart-tail-");
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    packstore.store(payload(1)).await.unwrap();
    assert_eq!(packstore.stop_writes(&[1]).await.unwrap(), vec![64]);
    assert_eq!(packstore.sizes().await.unwrap(), vec![64, 0]);

    packstore.restart_writes(&[1]).await;

    assert_eq!(packstore.sizes().await.unwrap(), vec![64]);
}

/// Resuming a packstore whose packfiles are loaded loads none again, though none takes writes.
#[tokio::test]
async fn resume_loads_the_packfiles_once() {
    let dir = TempDir::new("packstore-resume-");
    PackStore::new(Some(dir.to_path_buf()), 1, None)
        .store(payload(1))
        .await
        .unwrap();

    let packstore = PackStore::new(Some(dir.to_path_buf()), 0, None);
    packstore.stop_writes(&[1]).await.unwrap();
    packstore.resume().await.unwrap();

    assert_eq!(packstore.sizes().await.unwrap(), vec![64]);
}

/// The directory a packstore over `dir` keeps its packfiles in, holding a file for each of
/// `files`, packfile `n + 1` holding `files[n]`.
fn packfiles_on_disk(dir: &TempDir, files: &[&[u8]]) -> std::path::PathBuf {
    let pack = dir.join("pack");
    std::fs::create_dir_all(&pack).unwrap();
    for (index, bytes) in files.iter().enumerate() {
        std::fs::write(pack.join((index + 1).to_string()), bytes).unwrap();
    }
    pack
}

/// A load that fails part way leaves no packfile loaded, so that the next call loads them all
/// rather than treating the first ones as every packfile there is.
#[tokio::test]
async fn a_load_that_fails_part_way_loads_nothing() {
    let dir = TempDir::new("packstore-failed-load-");
    let pack = packfiles_on_disk(&dir, &[&[1; 64], &[2; 64], &[3; 64]]);
    let second = pack.join("2");
    let aside = pack.join("2.aside");
    std::fs::rename(&second, &aside).unwrap();
    std::fs::create_dir(&second).unwrap();
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);

    assert!(packstore.resume().await.is_err());
    assert!(packstore.sizes().await.is_err());

    std::fs::remove_dir(&second).unwrap();
    std::fs::rename(&aside, &second).unwrap();
    assert_eq!(packstore.sizes().await.unwrap(), vec![64, 64, 64]);
    assert_eq!(std::fs::read(&second).unwrap(), vec![2; 64]);
    assert_eq!(std::fs::read(pack.join("3")).unwrap(), vec![3; 64]);
}

/// Reopening packfiles to writes before the packstore is loaded leaves the packfiles on disk as
/// they are.
#[tokio::test]
async fn restarting_writes_before_loading_leaves_the_packfiles_alone() {
    let dir = TempDir::new("packstore-restart-unloaded-");
    let pack = packfiles_on_disk(&dir, &[&[1; 64]]);
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);

    packstore.restart_writes(&[1]).await;

    assert_eq!(std::fs::read(pack.join("1")).unwrap(), vec![1; 64]);
    assert_eq!(packstore.load(1, 0, 64).await.unwrap(), payload(1));
}

/// A packfile opened to writes over a file already at its path keeps the file's bytes and takes
/// writes after them.
#[tokio::test]
async fn a_new_packfile_keeps_a_file_already_at_its_path() {
    let dir = TempDir::new("packstore-stray-file-");
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    packstore.store(payload(1)).await.unwrap();
    std::fs::write(dir.join("pack").join("2"), [2; 64]).unwrap();

    packstore.stop_writes(&[1]).await.unwrap();
    let stored = packstore.store(payload(3)).await.unwrap();

    assert_eq!((stored.id, stored.offset), (2, 64));
    assert_eq!(packstore.load(2, 0, 64).await.unwrap(), payload(2));
    assert_eq!(packstore.load(2, 64, 64).await.unwrap(), payload(3));
}

/// Truncating a packfile empties its file, and the packfiles discarded at the end lose their
/// files: truncating packfiles 1 and 2, with packfile 3 empty, leaves packfile 1 empty on disk.
#[tokio::test]
async fn truncating_empties_or_removes_the_packfile_files() {
    let dir = TempDir::new("packstore-truncate-disk-");
    let pack = dir.join("pack");
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    packstore.store(payload(1)).await.unwrap();
    packstore.stop_writes(&[1]).await.unwrap();
    assert_eq!(packstore.store(payload(2)).await.unwrap().id, 2);
    packstore.stop_writes(&[2]).await.unwrap();

    packstore.truncate(1, ()).await.unwrap();
    assert_eq!(std::fs::metadata(pack.join("1")).unwrap().len(), 0);
    packstore.truncate(2, ()).await.unwrap();

    assert_eq!(packstore.sizes().await.unwrap(), vec![0]);
    assert_eq!(std::fs::metadata(pack.join("1")).unwrap().len(), 0);
    assert!(!pack.join("2").exists());
    assert!(!pack.join("3").exists());
}

/// A truncate that fails is reported and leaves the packfile out of writes, rather than taking
/// writes into a file that still holds its bytes. A FIFO at the packfile's path opens for reading
/// and writing but cannot be truncated.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_failed_truncate_is_reported_and_takes_no_writes() {
    let dir = TempDir::new("packstore-truncate-fails-");
    let pack = packfiles_on_disk(&dir, &[&[1; 64], &[2; 64]]);
    std::fs::remove_file(pack.join("1")).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(pack.join("1"))
        .status()
        .unwrap();
    assert!(made.success());
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    packstore.stop_writes(&[1]).await.unwrap();

    assert!(packstore.truncate(1, ()).await.is_err());

    assert_ne!(packstore.store(payload(3)).await.unwrap().id, 1);
}

/// Stopping writes with an id that names no packfile fails and stops none of them.
#[tokio::test]
async fn stopping_writes_with_an_invalid_id_stops_none() {
    let dir = TempDir::new("packstore-stop-invalid-");
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    packstore.store(payload(1)).await.unwrap();

    assert!(packstore.stop_writes(&[1, 9]).await.is_err());

    assert_eq!(packstore.store(payload(2)).await.unwrap().id, 1);
}

/// A packfile that takes writes is not truncated.
#[tokio::test]
async fn a_writeable_packfile_is_not_truncated() {
    let dir = TempDir::new("packstore-truncate-writeable-");
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    packstore.store(payload(1)).await.unwrap();

    assert!(packstore.truncate(1, ()).await.is_err());

    assert_eq!(packstore.load(1, 0, 64).await.unwrap(), payload(1));
}

/// A packfile missing below the highest id on disk loads as an empty packfile, keeping the ids
/// of the packfiles after it.
#[tokio::test]
async fn a_missing_packfile_loads_empty() {
    let dir = TempDir::new("packstore-missing-");
    let pack = packfiles_on_disk(&dir, &[&[1; 64], &[2; 64], &[3; 64]]);
    std::fs::remove_file(pack.join("2")).unwrap();
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);

    assert_eq!(packstore.sizes().await.unwrap(), vec![64, 0, 64]);
    assert_eq!(packstore.load(3, 0, 64).await.unwrap(), payload(3));
}

/// Stores in flight together on one packfile each reserve their own range, so that none
/// overlaps another and each reads back.
#[tokio::test]
async fn concurrent_stores_take_disjoint_ranges() {
    let dir = TempDir::new("packstore-concurrent-");
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    let payloads: Vec<Bytes> = (0..32u8)
        .map(|byte| Bytes::from(vec![byte; 100 + byte as usize]))
        .collect();

    let stored = futures::future::join_all(
        payloads
            .iter()
            .map(|payload| packstore.store(payload.clone())),
    )
    .await;

    let mut ranges = vec![];
    for (payload, stored) in payloads.iter().zip(stored) {
        let stored = stored.unwrap();
        assert_eq!(stored.id, 1);
        let size = payload.len() as u32;
        assert_eq!(
            packstore.load(1, stored.offset, size).await.unwrap(),
            *payload
        );
        ranges.push((stored.offset, stored.offset + size));
    }
    ranges.sort_unstable();
    assert!(
        ranges.windows(2).all(|pair| pair[0].1 == pair[1].0),
        "the ranges are disjoint and leave no gap"
    );
    assert_eq!(
        packstore.sizes().await.unwrap(),
        vec![ranges.last().unwrap().1 as usize]
    );
}

/// A load from a packfile, and another write to it, do not wait for a write to it that is still in
/// flight.
#[tokio::test]
async fn a_load_and_a_write_go_on_during_a_write_to_their_packfile() {
    let dir = TempDir::new("packstore-load-during-write-");
    let packstore = Arc::new(PackStore::new(Some(dir.to_path_buf()), 1, None));
    let first = packstore.store(payload(1)).await.unwrap();

    let reserved = pause_at(PausePoint::Reserved);
    let writer = {
        let packstore = packstore.clone();
        lore_base::lore_spawn!(async move { packstore.store(payload(2)).await })
    };
    reserved.reached.notified().await;

    let loaded =
        tokio::time::timeout(Duration::from_secs(10), packstore.load(1, first.offset, 64)).await;
    let third = tokio::time::timeout(Duration::from_secs(10), packstore.store(payload(3))).await;
    reserved.resume.notify_one();
    assert_eq!(
        loaded
            .expect("the load does not wait for the write")
            .unwrap(),
        payload(1)
    );
    let third = third
        .expect("the other write does not wait for the write")
        .unwrap();
    assert_eq!((third.id, third.offset), (1, 128));
    let second = writer.await.unwrap().unwrap();
    assert_eq!((second.id, second.offset), (1, 64));
    assert_eq!(packstore.load(1, 64, 64).await.unwrap(), payload(2));
    assert_eq!(packstore.load(1, 128, 64).await.unwrap(), payload(3));
}

/// A sync that claims the dirty mark while a write is in flight does not cover the write, so the
/// packfile is dirty again once the write lands, for the next sync to cover it.
#[tokio::test]
async fn a_write_landing_after_a_sync_leaves_the_packfile_dirty() {
    let dir = TempDir::new("packstore-dirty-after-sync-");
    let packstore = Arc::new(PackStore::new(Some(dir.to_path_buf()), 1, None));
    packstore.store(payload(1)).await.unwrap();
    packstore.flush(1, true).await.unwrap();
    assert!(!packstore.is_dirty(1).await);

    let reserved = pause_at(PausePoint::Reserved);
    let writer = {
        let packstore = packstore.clone();
        lore_base::lore_spawn!(async move { packstore.store(payload(2)).await })
    };
    reserved.reached.notified().await;
    packstore.flush(1, true).await.unwrap();
    reserved.resume.notify_one();
    writer.await.unwrap().unwrap();

    assert!(
        packstore.is_dirty(1).await,
        "the write is left for the next sync"
    );
}

/// A failed write gives back the range it reserved, so the next write takes it.
#[tokio::test]
async fn a_failed_write_gives_its_range_back() {
    let dir = TempDir::new("packstore-failed-write-");
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    packstore.store(payload(1)).await.unwrap();

    fail_packfile_writes(1);
    assert!(packstore.store(payload(2)).await.is_err());

    assert_eq!(packstore.sizes().await.unwrap(), vec![64]);
    let stored = packstore.store(payload(3)).await.unwrap();
    assert_eq!((stored.id, stored.offset), (1, 64));
    assert_eq!(packstore.load(1, 64, 64).await.unwrap(), payload(3));
}

/// A failed write with another range reserved after it keeps its range, as a hole, so that the
/// later write stays where it landed.
#[tokio::test]
async fn a_failed_write_before_another_leaves_a_hole() {
    let dir = TempDir::new("packstore-failed-write-hole-");
    let packstore = Arc::new(PackStore::new(Some(dir.to_path_buf()), 1, None));

    let reserved = pause_at(PausePoint::Reserved);
    let failing = {
        let packstore = packstore.clone();
        lore_base::lore_spawn!(async move { packstore.store(payload(1)).await })
    };
    reserved.reached.notified().await;
    let later = packstore.store(payload(2)).await.unwrap();
    assert_eq!((later.id, later.offset), (1, 64));

    fail_packfile_writes(1);
    reserved.resume.notify_one();
    assert!(failing.await.unwrap().is_err());

    assert_eq!(packstore.sizes().await.unwrap(), vec![128]);
    assert_eq!(packstore.load(1, 64, 64).await.unwrap(), payload(2));
}

/// A packfile at the size limit takes no reservation, even before it is marked full: with a write
/// reserved across the limit still in flight, the next write goes to a new packfile rather than
/// further past the limit. The packfile is a sparse file just under the limit.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_packfile_at_the_size_limit_takes_no_reservation() {
    const LIMIT: u64 = 3 * 1024 * 1024 * 1024;
    let dir = TempDir::new("packstore-size-limit-");
    let pack = dir.join("pack");
    std::fs::create_dir_all(&pack).unwrap();
    std::fs::File::create(pack.join("1"))
        .unwrap()
        .set_len(LIMIT - 32)
        .unwrap();
    let packstore = Arc::new(PackStore::new(Some(dir.to_path_buf()), 1, None));

    let reserved = pause_at(PausePoint::Reserved);
    let crossing = {
        let packstore = packstore.clone();
        lore_base::lore_spawn!(async move { packstore.store(payload(1)).await })
    };
    reserved.reached.notified().await;
    let next = {
        let packstore = packstore.clone();
        lore_base::lore_spawn!(async move { packstore.store(payload(2)).await })
    };
    wait_until(|| packstore.list_change_pending(), &next).await;
    assert!(
        !next.is_finished(),
        "the next write marks packfile 1 full, behind the crossing write"
    );
    reserved.resume.notify_one();

    let crossing = crossing.await.unwrap().unwrap();
    assert_eq!((crossing.id, u64::from(crossing.offset)), (1, LIMIT - 32));
    let next = next.await.unwrap().unwrap();
    assert_eq!((next.id, next.offset), (2, 0));
}

/// A packfile held in memory stops taking writes at the size limit, as one on disk does: the write
/// that reaches the limit lands in it, and the next goes to a new packfile, rather than past the
/// limit, where its offset would no longer fit an entry's 32 bits.
#[tokio::test]
async fn a_packfile_in_memory_stops_at_the_size_limit() {
    limit_packfile_size(128);
    let packstore = PackStore::new(None, 1, None);

    let mut stored = vec![];
    for byte in 1..=3 {
        stored.push((packstore.store(payload(byte)).await.unwrap(), byte));
    }
    limit_packfile_size(0);

    let locations: Vec<_> = stored.iter().map(|(at, _)| (at.id, at.offset)).collect();
    assert_eq!(locations, vec![(1, 0), (1, 64), (2, 0)]);
    for (at, byte) in stored {
        assert_eq!(
            packstore.load(at.id, at.offset, 64).await.unwrap(),
            payload(byte)
        );
    }
}

/// A packfile held in memory reads back each payload whole, by `load` and by `load_into`, a payload
/// that lies across two of its segments included, and the whole of what it holds in one read, and
/// reserves less than twice what it holds. Payloads of 4, 4 and 6 bytes go in segments of 4, 4 and
/// 8 bytes, so the next payload of 4 bytes lies in the last 2 bytes of the third segment and the
/// first 2 of a fourth, of 16 bytes. A read of a range it does not hold all of fails: before any
/// write, at or past the end, and running past the end from inside a segment.
#[tokio::test]
async fn a_packfile_in_memory_reads_back_payloads_across_its_segments() {
    let packstore = PackStore::new(None, 1, None);
    assert!(packstore.load(1, 0, 4).await.unwrap_err().is_internal());

    let mut stored = vec![];
    let mut written = vec![];
    for (byte, size) in (1u8..).zip([4usize, 4, 6, 4, 9, 1, 30, 17]) {
        let payload = Bytes::from(vec![byte; size]);
        stored.push((packstore.store(payload.clone()).await.unwrap(), payload));
        written.extend(vec![byte; size]);
    }

    for (at, payload) in &stored {
        let size = payload.len() as u32;
        assert_eq!(
            &packstore.load(at.id, at.offset, size).await.unwrap(),
            payload
        );
        let mut buffer = vec![0u8; payload.len()];
        // SAFETY: the buffer outlives the read and nothing else touches it until `dst` is dropped.
        let mut dst = unsafe { CallerBuffer::new(buffer.as_mut_ptr(), buffer.len()) };
        packstore
            .load_into(at.id, at.offset, size, &mut dst)
            .await
            .unwrap();
        drop(dst);
        assert_eq!(buffer, payload.as_ref());
    }
    assert_eq!(
        packstore.load(1, 0, written.len() as u32).await.unwrap(),
        written
    );

    let (held, reserved) = packstore.memory_held_and_reserved().await;
    assert_eq!(held, 75);
    assert!(reserved < 2 * held, "{reserved} bytes reserved for {held}");
    for (offset, size) in [(75, 1), (76, 1), (100, 1), (73, 4), (62, 14)] {
        assert!(
            packstore
                .load(1, offset, size)
                .await
                .unwrap_err()
                .is_internal(),
            "{size} bytes at {offset}"
        );
    }
    let mut buffer = vec![0u8; 4];
    // SAFETY: the buffer outlives the read and nothing else touches it until `dst` is dropped.
    let mut dst = unsafe { CallerBuffer::new(buffer.as_mut_ptr(), buffer.len()) };
    assert!(
        packstore
            .load_into(1, 73, 4, &mut dst)
            .await
            .unwrap_err()
            .is_internal()
    );
}

/// A packfile held in memory opens no segment larger than it takes before its size limit, unless a
/// payload needs it: with a limit of 96 bytes, payloads of 48 and 40 bytes go in segments of 48,
/// and the next payload of 16 bytes, which still starts below the limit, fills the second segment
/// and puts its last 8 bytes in a segment of 8 bytes, not one of 96.
#[tokio::test]
async fn a_packfile_in_memory_reserves_less_than_its_size_limit_and_a_payload() {
    limit_packfile_size(96);
    let packstore = PackStore::new(None, 1, None);

    for (byte, size) in (1u8..).zip([48usize, 40, 16]) {
        let at = packstore
            .store(Bytes::from(vec![byte; size]))
            .await
            .unwrap();
        assert_eq!(at.id, 1);
    }
    limit_packfile_size(0);

    let (held, reserved) = packstore.memory_held_and_reserved().await;
    assert_eq!(held, 104);
    assert!(
        reserved < 96 + 48,
        "{reserved} bytes reserved for {held}, under a limit of 96"
    );
}

/// A write abandoned in flight holds the packfile list until the driver is done with its buffer,
/// so that stopping writes to the packfile, which a truncate follows, waits for the write and not
/// for the store that issued it.
#[tokio::test]
async fn an_abandoned_write_holds_the_packfile_list_until_it_completes() {
    let dir = TempDir::new("packstore-abandoned-write-");
    let packstore = Arc::new(PackStore::new(Some(dir.to_path_buf()), 1, None));

    let in_flight = hold_packfile_write();
    let store = {
        let packstore = packstore.clone();
        lore_base::lore_spawn!(async move { packstore.store(payload(1)).await })
    };
    in_flight.issued.notified().await;
    store.abort();
    assert!(store.await.unwrap_err().is_cancelled());

    let stop = {
        let packstore = packstore.clone();
        lore_base::lore_spawn!(async move { packstore.stop_writes(&[1]).await })
    };
    wait_until(|| packstore.list_change_pending(), &stop).await;
    assert!(
        !stop.is_finished(),
        "stopping writes waits for the write in flight"
    );
    in_flight.complete();
    assert_eq!(stop.await.unwrap().unwrap(), vec![64]);
}

/// A truncate abandoned in flight keeps its completion until it lands, as the driver keeps a
/// truncate it was handed, so the share of its group's writes a store passes keeps the flock, and
/// the group's next flush, waiting until the packfile is empty.
#[tokio::test]
async fn an_abandoned_truncate_keeps_its_completion_until_it_lands() {
    let dir = TempDir::new("packstore-abandoned-truncate-");
    let packstore = Arc::new(PackStore::new(Some(dir.to_path_buf()), 1, None));
    packstore.store(payload(1)).await.unwrap();
    packstore.stop_writes(&[1]).await.unwrap();
    let writes: Arc<tokio::sync::RwLock<()>> = Arc::default();

    let in_flight = lore_storage::test_util::hold_store_write();
    let truncate = {
        let packstore = packstore.clone();
        let share = Arc::clone(&writes).read_owned().await;
        lore_base::lore_spawn!(async move { packstore.truncate(1, share).await })
    };
    in_flight.issued.notified().await;
    truncate.abort();
    assert!(truncate.await.unwrap_err().is_cancelled());
    assert!(
        writes.try_write().is_err(),
        "the abandoned truncate keeps its completion"
    );

    in_flight.complete();
    assert!(writes.try_write().is_ok(), "until it lands");
}

/// Obliterating a range overwrites it with zeros and syncs the packfile, leaving the payloads
/// beside it as they were.
#[tokio::test]
async fn obliterating_a_range_zeroes_and_syncs_it() {
    let dir = TempDir::new("packstore-obliterate-");
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    let doomed = packstore.store(payload(1)).await.unwrap();
    let kept = packstore.store(payload(2)).await.unwrap();

    packstore.obliterate(1, doomed.offset, 64).await.unwrap();

    assert_eq!(
        packstore.load(1, doomed.offset, 64).await.unwrap(),
        Bytes::from(vec![0; 64])
    );
    assert_eq!(
        packstore.load(1, kept.offset, 64).await.unwrap(),
        payload(2)
    );
    assert!(!packstore.is_dirty(1).await, "the zeros are synced");
}

/// A failed sync leaves the packfile dirty and fails every later sync of it, as a later sync could
/// succeed without the writes the failed one dropped, and takes the packfile out of writes.
#[tokio::test]
async fn a_failed_sync_fails_every_later_sync_of_the_packfile_and_stops_its_writes() {
    let dir = TempDir::new("packstore-failed-sync-");
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    assert_eq!(packstore.store(payload(1)).await.unwrap().id, 1);

    fail_packfile_syncs(1);
    assert!(packstore.flush_all(true).await.is_err());
    assert!(
        packstore.flush_all(true).await.is_err(),
        "a later sync fails too"
    );
    assert!(packstore.is_dirty(1).await);
    assert!(!packstore.writeable_ids().await.contains(&1));
    assert_eq!(packstore.store(payload(2)).await.unwrap().id, 2);
}

/// A failed sync of one packfile, as a flush of it or an obliterate in it runs, takes the packfile
/// out of writes.
#[tokio::test]
async fn a_failed_sync_of_one_packfile_stops_its_writes() {
    let dir = TempDir::new("packstore-failed-flush-");
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    packstore.store(payload(1)).await.unwrap();
    fail_packfile_syncs(1);
    assert!(packstore.flush(1, true).await.is_err());
    assert!(!packstore.writeable_ids().await.contains(&1));

    assert_eq!(packstore.store(payload(2)).await.unwrap().id, 2);
    fail_packfile_syncs(1);
    packstore.obliterate(2, 0, 64).await.unwrap();
    assert!(!packstore.writeable_ids().await.contains(&2));
}

/// Restarting writes leaves out a packfile whose sync failed.
#[tokio::test]
async fn restarting_writes_leaves_out_a_packfile_whose_sync_failed() {
    let dir = TempDir::new("packstore-restart-failed-");
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    packstore.store(payload(1)).await.unwrap();
    packstore.stop_writes(&[1]).await.unwrap();
    fail_packfile_syncs(1);
    assert!(packstore.flush(1, true).await.is_err());

    packstore.restart_writes(&[1]).await;
    assert!(!packstore.writeable_ids().await.contains(&1));
}

/// A packfile that fills is synced and then settled, so that a bucket file need not record its
/// size, while the packfile opened in its place is recorded. The packfile is a sparse file just
/// under the limit.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_packfile_that_fills_is_synced_and_settled() {
    const LIMIT: u64 = 3 * 1024 * 1024 * 1024;
    let dir = TempDir::new("packstore-settle-");
    let pack = packfiles_on_disk(&dir, &[]);
    std::fs::File::create(pack.join("1"))
        .unwrap()
        .set_len(LIMIT - 32)
        .unwrap();
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    assert_eq!(packstore.store(payload(1)).await.unwrap().id, 1);

    for _ in 0..10_000 {
        if packstore.is_settled(1).await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(packstore.is_settled(1).await);
    assert!(!packstore.is_dirty(1).await, "the sync covers the write");
    let mut sizes = [PackfileSize::default(); 4];
    assert_eq!(packstore.unsettled_sizes(&mut sizes).await, Some(1));
    assert_eq!(sizes[0], PackfileSize { id: 2, size: 0 });
}

/// A packfile filled and closed before its settling sync took the packfile list reopens dirty and
/// not settled, so that bucket files go on recording its size and the next flush syncs it.
#[tokio::test]
async fn a_packfile_closed_before_it_settled_reopens_unsettled() {
    const LIMIT: u64 = 3 * 1024 * 1024 * 1024;
    let dir = TempDir::on_disk("packstore-closed-unsettled-");
    let pack = packfiles_on_disk(&dir, &[]);
    std::fs::File::create(pack.join("1"))
        .unwrap()
        .set_len(LIMIT - 32)
        .unwrap();
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    assert_eq!(packstore.store(payload(1)).await.unwrap().id, 1);
    assert!(
        packstore.release_files(),
        "closed before the settling sync ran"
    );

    packstore.resume().await.unwrap();
    assert!(!packstore.is_settled(1).await);
    assert!(packstore.is_dirty(1).await);
    let mut sizes = [PackfileSize::default(); 4];
    let count = packstore.unsettled_sizes(&mut sizes).await.unwrap();
    assert!(sizes[..count].contains(&PackfileSize {
        id: 1,
        size: (LIMIT + 32) as u32
    }));
}

/// A packfile opened at the size limit is taken to be settled, until it is truncated.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_packfile_opened_at_the_size_limit_is_settled() {
    const LIMIT: u64 = 3 * 1024 * 1024 * 1024;
    let dir = TempDir::new("packstore-opened-full-");
    let pack = packfiles_on_disk(&dir, &[]);
    std::fs::File::create(pack.join("1"))
        .unwrap()
        .set_len(LIMIT)
        .unwrap();
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    packstore.resume().await.unwrap();

    let mut sizes = [PackfileSize::default(); 4];
    assert_eq!(packstore.unsettled_sizes(&mut sizes).await, Some(1));
    assert_eq!(sizes[0], PackfileSize { id: 2, size: 0 });

    packstore.truncate(1, ()).await.unwrap();
    assert_eq!(packstore.unsettled_sizes(&mut sizes).await, Some(1));
    assert_eq!(sizes[0], PackfileSize { id: 1, size: 0 });
}

/// The sizes of the packfiles not settled are the bytes reserved in them, and a slice too short
/// to hold them gets none.
#[tokio::test]
async fn unsettled_sizes_are_the_bytes_reserved_in_the_packfiles_not_settled() {
    let dir = TempDir::new("packstore-unsettled-");
    packfiles_on_disk(&dir, &[&[1; 64], &[2; 32]]);
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    assert_eq!(packstore.store(payload(3)).await.unwrap().id, 1);

    let mut sizes = [PackfileSize::default(); 2];
    assert_eq!(packstore.unsettled_sizes(&mut sizes).await, Some(2));
    assert_eq!(
        sizes,
        [
            PackfileSize { id: 1, size: 128 },
            PackfileSize { id: 2, size: 32 }
        ]
    );
    assert_eq!(packstore.unsettled_sizes(&mut sizes[..1]).await, None);
}

/// Packfiles not yet loaded are left out of the sizes, and stay unloaded: no write in the process
/// went to them. Loaded, the store would open a packfile to take writes.
#[tokio::test]
async fn unsettled_sizes_leave_out_packfiles_not_loaded() {
    let dir = TempDir::new("packstore-unloaded-");
    let pack = packfiles_on_disk(&dir, &[]);
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);

    let mut sizes = [PackfileSize::default(); 2];
    assert_eq!(packstore.unsettled_sizes(&mut sizes).await, Some(0));
    assert!(!pack.join("1").exists(), "no packfile is opened");
}

/// A packfile closed holding a write no sync covered keeps its size among the unsettled sizes
/// without being opened again, and the next flush that syncs opens and syncs it. Once synced, a
/// closed packfile is left out.
#[tokio::test]
async fn a_closed_packfile_keeps_its_unsettled_size_and_its_sync() {
    let dir = TempDir::new("packstore-released-");
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    assert_eq!(packstore.store(payload(1)).await.unwrap().id, 1);
    packstore.release_files();

    let mut sizes = [PackfileSize::default(); 2];
    assert_eq!(packstore.unsettled_sizes(&mut sizes).await, Some(1));
    assert_eq!(sizes[0], PackfileSize { id: 1, size: 64 });
    assert_eq!(
        packstore.open_packfiles().await,
        0,
        "and no packfile is opened"
    );

    packstore.flush_all(true).await.unwrap();
    assert!(!packstore.is_dirty(1).await, "the flush synced it");
    packstore.release_files();
    assert_eq!(packstore.unsettled_sizes(&mut sizes).await, Some(0));
}

/// A packfile shorter when opened than recorded, or missing, is short of the recorded size, and a
/// truncated packfile counts as opened empty.
#[tokio::test]
async fn a_packfile_shorter_when_opened_than_recorded_is_short_of_it() {
    let dir = TempDir::new("packstore-short-");
    packfiles_on_disk(&dir, &[&[1; 64], &[2; 64]]);
    let packstore = PackStore::new(Some(dir.to_path_buf()), 1, None);
    assert_eq!(packstore.store(payload(3)).await.unwrap().id, 1);

    let recorded = |id, size| [PackfileSize { id, size }];
    assert!(!packstore.short_of(recorded(1, 64)).await.unwrap());
    assert!(
        packstore.short_of(recorded(1, 128)).await.unwrap(),
        "a write after opening does not count"
    );
    assert!(packstore.short_of(recorded(3, 1)).await.unwrap());
    assert!(!packstore.short_of(recorded(3, 0)).await.unwrap());
    assert_eq!(packstore.opened_lengths().await.unwrap(), vec![64, 64]);

    packstore.stop_writes(&[1]).await.unwrap();
    packstore.truncate(1, ()).await.unwrap();
    assert_eq!(packstore.opened_lengths().await.unwrap(), vec![0, 64]);
}
