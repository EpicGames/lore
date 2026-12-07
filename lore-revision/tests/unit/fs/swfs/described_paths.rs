// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The paths a thaw describes for what an operation wrote: the written paths and the directories
//! leading to them.
use std::collections::BTreeSet;

use lore_revision::fs::swfs::state::directories_leading_to;
use lore_revision::fs::swfs::state::merged_paths;

/// The written paths and every directory leading to one, sorted, each once: found by adding
/// each path and each directory above it to a sorted set.
fn expected(written: &[&str]) -> Vec<String> {
    let mut paths = BTreeSet::new();
    for path in written {
        let mut path = *path;
        while !path.is_empty() && paths.insert(path.to_owned()) {
            path = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
    }
    paths.into_iter().collect()
}

fn described(written: &[&str]) -> Vec<String> {
    let mut written: Vec<String> = written.iter().map(|path| (*path).to_owned()).collect();
    written.sort_unstable();
    let directories = directories_leading_to(&written);
    merged_paths(written, &directories)
}

/// The paths described are the written paths and every directory leading to one, sorted and each
/// once: with nothing written, a path at the top, paths deep in one directory and in several, a
/// written path that is also a directory of another, a name that sorts between a directory and
/// what it holds, and directories in two spellings.
#[test]
fn the_paths_described_are_the_written_paths_and_the_directories_leading_to_them() {
    for written in [
        &[][..],
        &["top.txt"][..],
        &["a/b/c.txt", "a/b/d.txt", "a/e.txt"][..],
        &["a/b/c/d/e.txt", "x/y/z.txt", "a/b/f.txt"][..],
        &["a", "a/b/c.txt", "a/b"][..],
        &["a.b", "a/x.txt"][..],
        &["a", "a.txt", "a/b.txt", "a0/c.txt", "a/b/c.txt"][..],
        &["Src/x.txt", "src/y.txt", "SRC"][..],
    ] {
        assert_eq!(described(written), expected(written), "{written:?} written");
    }
}

/// A written path that is a directory leading to another is among the directories.
#[test]
fn a_written_directory_leading_to_a_written_path_is_among_the_directories() {
    let written = ["a".to_owned(), "a/b/c.txt".to_owned(), "top.txt".to_owned()];
    assert_eq!(directories_leading_to(&written), ["a", "a/b"]);
}
